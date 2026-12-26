//! systemd-analyze — Analyze and debug the system manager.
//!
//! A drop-in replacement for `systemd-analyze(1)`. Provides various
//! subcommands for inspecting boot performance, validating unit files,
//! parsing calendar/time expressions, and querying the service manager.

use clap::{Parser, Subcommand};
use libsystemd::calendar_spec::CalendarSpec;
use std::fmt;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

// ── CLI ───────────────────────────────────────────────────────────────────

#[derive(Parser, Debug)]
#[command(
    name = "systemd-analyze",
    about = "Analyze and debug the system manager",
    version,
    disable_help_subcommand = true
)]
struct Cli {
    /// Operate on the system instance (default)
    #[arg(long, global = true)]
    system: bool,

    /// Operate on the user instance
    #[arg(long, global = true)]
    user: bool,

    /// Do not pipe output into a pager
    #[arg(long, global = true)]
    no_pager: bool,

    /// Control recursive error checking (verify). Accepted globally, i.e. it
    /// may precede the verb (`--recursive-errors=no verify ...`) as upstream's
    /// getopt allows, as well as follow it. Parsed for compatibility; ignored.
    #[arg(long, global = true, value_name = "MODE")]
    recursive_errors: Option<String>,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Show time spent in the kernel, initrd, and userspace during boot
    Time,

    /// List running units ordered by time to initialize
    Blame {
        /// Do not pipe output into a pager
        #[arg(long)]
        no_pager: bool,
    },

    /// Print a tree of the time-critical chain of units
    #[command(name = "critical-chain")]
    CriticalChain {
        /// Unit(s) to show the chain for (default: default.target)
        units: Vec<String>,

        /// Fuzz timespan for chain analysis
        #[arg(long)]
        fuzz: Option<String>,

        /// Do not pipe output into a pager
        #[arg(long)]
        no_pager: bool,
    },

    /// Generate a dependency graph in dot(1) format
    Dot {
        /// Pattern(s) to filter unit names (glob)
        patterns: Vec<String>,

        /// Show 'Requires' dependencies
        #[arg(long)]
        require: bool,

        /// Show ordering dependencies (After/Before)
        #[arg(long)]
        order: bool,

        /// From pattern (can be specified multiple times)
        #[arg(long)]
        from_pattern: Vec<String>,

        /// To pattern (can be specified multiple times)
        #[arg(long)]
        to_pattern: Vec<String>,
    },

    /// Normalize a calendar time specification and calculate next elapse
    Calendar {
        /// Calendar expression(s) to parse
        expressions: Vec<String>,

        /// Number of iterations to show
        #[arg(short = 'i', long, default_value_t = 1)]
        iterations: u32,

        /// Base time for relative calculations
        #[arg(long)]
        base_time: Option<String>,
    },

    /// Normalize a time span specification
    Timespan {
        /// Time span expression(s) to parse
        expressions: Vec<String>,
    },

    /// Normalize a timestamp specification
    Timestamp {
        /// Timestamp expression(s) to parse
        expressions: Vec<String>,
    },

    /// Compare two version strings.  With an operator
    /// (`lt`, `le`, `eq`, `ne`, `ge`, `gt`) exit 0 if the comparison
    /// holds, otherwise non-zero.  Without an operator print one of
    /// `<` / `==` / `>` depending on the relative ordering.
    #[command(name = "compare-versions")]
    CompareVersions {
        /// Versions and optional operator: `VER1 OP VER2` or `VER1 VER2`
        args: Vec<String>,
    },

    /// Verify unit file(s) for correctness
    Verify {
        /// Unit file(s) to verify
        files: Vec<String>,

        /// Also check man page references
        #[arg(long, num_args = 0..=1, default_missing_value = "yes")]
        man: Option<String>,

        /// Also check generator output
        #[arg(long)]
        generators: Option<String>,
    },

    /// Evaluate Condition*= and Assert*= expressions
    Condition {
        /// Condition expression(s) to evaluate
        expressions: Vec<String>,

        /// Unit to evaluate conditions for
        #[arg(long)]
        unit: Option<String>,
    },

    /// List unit file search paths
    #[command(name = "unit-paths")]
    UnitPaths,

    /// Get/set the log level of the manager
    #[command(name = "log-level")]
    LogLevel {
        /// New log level to set (omit to query current level)
        level: Option<String>,
    },

    /// Get/set the log target of the manager
    #[command(name = "log-target")]
    LogTarget {
        /// New log target to set (omit to query current target)
        target: Option<String>,
    },

    /// Get/set service watchdog state
    #[command(name = "service-watchdogs")]
    ServiceWatchdogs {
        /// New state (yes/no) (omit to query current state)
        state: Option<String>,
    },

    /// Get the log level (legacy alias)
    #[command(name = "get-log-level")]
    GetLogLevel,

    /// Set the log level (legacy alias)
    #[command(name = "set-log-level")]
    SetLogLevel {
        /// Log level to set
        level: String,
    },

    /// Get the log target (legacy alias)
    #[command(name = "get-log-target")]
    GetLogTarget,

    /// Set the log target (legacy alias)
    #[command(name = "set-log-target")]
    SetLogTarget {
        /// Log target to set
        target: String,
    },

    /// Show service security assessment
    Security {
        /// Unit(s) to assess (default: all loaded services)
        units: Vec<String>,

        /// Do not pipe output into a pager
        #[arg(long)]
        no_pager: bool,
    },

    /// Generate an SVG plot of the boot sequence
    Plot,

    /// Inspect an ELF binary for embedded metadata
    #[command(name = "inspect-elf")]
    InspectElf {
        /// ELF binary path(s) to inspect
        files: Vec<String>,
    },

    /// Show file descriptor store contents of a service
    Fdstore {
        /// Service unit name
        unit: String,
        /// Output the entries as JSON (short or pretty).
        #[arg(long, value_name = "MODE")]
        json: Option<String>,
    },

    /// Analyze image dissection policies
    #[command(name = "image-policy")]
    ImagePolicy {
        /// Policy string(s) to parse and normalize
        policies: Vec<String>,
    },

    /// Show full contents of configuration files
    #[command(name = "cat-config")]
    CatConfig {
        /// Configuration file name(s) (e.g. "systemd/system.conf")
        items: Vec<String>,

        /// Show only non-comment, non-empty lines
        #[arg(long)]
        tldr: bool,
    },

    /// List unit files from search paths
    #[command(name = "unit-files")]
    UnitFiles {
        /// Pattern(s) to filter unit files (glob)
        patterns: Vec<String>,
    },

    /// Show TPM2 PCR (Platform Configuration Register) values
    Pcrs,

    /// Show the TPM2 SRK (Storage Root Key)
    Srk,

    /// Map systemd-specific exit statuses to/from their names
    #[command(name = "exit-status")]
    ExitStatus {
        /// Status name(s) or number(s) to look up (omit for full table)
        statuses: Vec<String>,
    },

    /// Map Linux capability names to/from their numbers
    Capability {
        /// Capability name(s) or number(s) to look up (omit for full table)
        capabilities: Vec<String>,

        /// Parse the single positional argument as a numeric capability mask
        #[arg(short = 'm', long)]
        mask: bool,
    },

    /// List CPU architectures and their support status
    Architectures {
        /// Architecture name(s) or the keywords native/uname/secondary (omit
        /// for the full table)
        architectures: Vec<String>,
        /// Output the entries as JSON (short or pretty).
        #[arg(long, value_name = "MODE")]
        json: Option<String>,
    },

    /// List known filesystems and their predefined sets
    Filesystems {
        /// Filesystem set name(s) like @basic-api (omit for the full listing)
        filesystems: Vec<String>,
    },

    /// List system calls and their predefined filter sets
    SyscallFilter {
        /// Syscall filter set name(s) like @basic-io (omit for the full listing)
        syscall_filters: Vec<String>,
    },

    /// List the properties that can be set for transient units
    TransientSettings {
        /// Unit type(s) like service, mount, socket
        properties: Vec<String>,
    },
}

// ── Boot timing data structures ───────────────────────────────────────────

/// Timing info for a single unit, read from /run/rust-systemd/timing/
#[derive(Debug, Clone)]
struct UnitTiming {
    name: String,
    /// Microseconds from manager start to unit activation start
    activating_us: u64,
    /// Microseconds from manager start to unit becoming active
    active_us: u64,
}

impl UnitTiming {
    fn duration_us(&self) -> u64 {
        self.active_us.saturating_sub(self.activating_us)
    }
}

/// Overall boot timing phases
#[derive(Debug, Clone, Default)]
struct BootTiming {
    firmware_us: Option<u64>,
    loader_us: Option<u64>,
    kernel_us: Option<u64>,
    initrd_us: Option<u64>,
    userspace_us: Option<u64>,
    total_us: Option<u64>,
}

// ── Time span constants ───────────────────────────────────────────────────

const USEC_PER_SEC: u64 = 1_000_000;
const USEC_PER_MSEC: u64 = 1_000;
const USEC_PER_MINUTE: u64 = 60 * USEC_PER_SEC;
const USEC_PER_HOUR: u64 = 60 * USEC_PER_MINUTE;
const USEC_PER_DAY: u64 = 24 * USEC_PER_HOUR;
const USEC_PER_WEEK: u64 = 7 * USEC_PER_DAY;
const USEC_PER_MONTH: u64 = 2_629_800 * USEC_PER_SEC; // 30.44 days
const USEC_PER_YEAR: u64 = 31_557_600 * USEC_PER_SEC; // 365.25 days

// ── Time span parsing ─────────────────────────────────────────────────────

/// A parsed time span value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TimeSpan {
    usec: u64,
}

impl TimeSpan {
    fn parse(input: &str) -> Result<Self, String> {
        let input = input.trim();

        if input == "infinity" {
            return Ok(TimeSpan { usec: u64::MAX });
        }

        // A plain number with no unit is seconds, matching C `systemd-analyze
        // timespan` (parse_time's default unit): `timespan 5` is 5 s, not 5 us.
        if let Ok(v) = input.parse::<u64>() {
            return Ok(TimeSpan {
                usec: v.saturating_mul(USEC_PER_SEC),
            });
        }

        let mut total: u64 = 0;
        let mut remaining = input;
        let mut found_any = false;

        while !remaining.is_empty() {
            remaining = remaining.trim_start();
            if remaining.is_empty() {
                break;
            }

            // Parse the numeric part
            let num_end = remaining
                .find(|c: char| !c.is_ascii_digit() && c != '.')
                .unwrap_or(remaining.len());

            if num_end == 0 {
                return Err(format!("Failed to parse time span: {input}"));
            }

            let num_str = &remaining[..num_end];
            let value: f64 = num_str
                .parse()
                .map_err(|_| format!("Invalid number in time span: {num_str}"))?;

            remaining = remaining[num_end..].trim_start();

            // Parse the unit suffix
            let (multiplier, unit_len) = parse_time_unit(remaining)?;

            total = total.saturating_add((value * multiplier as f64) as u64);
            remaining = &remaining[unit_len..];
            found_any = true;
        }

        if !found_any {
            return Err(format!("Failed to parse time span: {input}"));
        }

        Ok(TimeSpan { usec: total })
    }
}

impl fmt::Display for TimeSpan {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.usec == u64::MAX {
            return write!(f, "infinity");
        }
        if self.usec == 0 {
            return write!(f, "0");
        }

        let mut remaining = self.usec;
        let mut parts = Vec::new();

        let units: &[(u64, &str)] = &[
            (USEC_PER_YEAR, "y"),
            (USEC_PER_MONTH, "month"),
            (USEC_PER_WEEK, "w"),
            (USEC_PER_DAY, "d"),
            (USEC_PER_HOUR, "h"),
            (USEC_PER_MINUTE, "min"),
            (USEC_PER_SEC, "s"),
            (USEC_PER_MSEC, "ms"),
            (1, "us"),
        ];

        for &(divisor, suffix) in units {
            if remaining >= divisor {
                let count = remaining / divisor;
                remaining %= divisor;
                parts.push(format!("{count}{suffix}"));
            }
        }

        write!(f, "{}", parts.join(" "))
    }
}

/// Format microseconds into a human-readable duration string.
fn format_usec(usec: u64) -> String {
    if usec == 0 {
        return "0".to_string();
    }

    if usec < USEC_PER_MSEC {
        return format!("{}us", usec);
    }
    if usec < USEC_PER_SEC {
        let ms = usec as f64 / USEC_PER_MSEC as f64;
        return format!("{ms:.0}ms");
    }
    if usec < USEC_PER_MINUTE {
        let s = usec as f64 / USEC_PER_SEC as f64;
        return format!("{s:.3}s");
    }

    let span = TimeSpan { usec };
    format!("{span}")
}

/// Faithful port of C's `format_timespan` (src/basic/time-util.c): render a
/// microsecond duration into its "1h 30min" / "1.500000s" human form. The
/// `accuracy` (in usec) bounds the precision of the decimal shown for a
/// sub-minute value; `systemd-analyze timespan`'s TABLE_TIMESPAN uses 1 (whole
/// microsecond), so "1.5s" prints as "1.500000s" and "1s 1us" as "1.000001s".
/// Kept separate from [`format_usec`] (which the boot-time reports use with a
/// coarser, host-dependent precision).
fn format_timespan_full(mut t: u64, accuracy: u64) -> String {
    const TABLE: &[(&str, u64)] = &[
        ("y", USEC_PER_YEAR),
        ("month", USEC_PER_MONTH),
        ("w", USEC_PER_WEEK),
        ("d", USEC_PER_DAY),
        ("h", USEC_PER_HOUR),
        ("min", USEC_PER_MINUTE),
        ("s", USEC_PER_SEC),
        ("ms", USEC_PER_MSEC),
        ("us", 1),
    ];

    if t == u64::MAX {
        return "infinity".to_string();
    }
    if t == 0 {
        return "0".to_string();
    }

    let mut out = String::new();
    let mut something = false;
    for &(suffix, unit) in TABLE {
        if t == 0 {
            break;
        }
        if t < accuracy && something {
            break;
        }
        if t < unit {
            continue;
        }

        let a = t / unit;
        let mut b = t % unit;
        let mut done = false;

        // Show a sub-minute value with a remainder in decimal ("1.500000s").
        if t < USEC_PER_MINUTE && b > 0 {
            let mut j: i32 = 0;
            let mut cc = unit;
            while cc > 1 {
                j += 1;
                cc /= 10;
            }
            let mut cc = accuracy;
            while cc > 1 {
                b /= 10;
                j -= 1;
                cc /= 10;
            }
            if j > 0 {
                if something {
                    out.push(' ');
                }
                out.push_str(&format!("{a}.{b:0width$}{suffix}", width = j as usize));
                t = 0;
                done = true;
            }
        }

        if !done {
            if something {
                out.push(' ');
            }
            out.push_str(&format!("{a}{suffix}"));
            t = b;
        }

        something = true;
    }

    out
}

/// Parse a time unit suffix and return (multiplier_in_usec, chars_consumed).
fn parse_time_unit(s: &str) -> Result<(u64, usize), String> {
    let units: &[(&str, u64)] = &[
        ("microseconds", 1),
        ("microsecond", 1),
        ("milliseconds", USEC_PER_MSEC),
        ("millisecond", USEC_PER_MSEC),
        ("minutes", USEC_PER_MINUTE),
        ("minute", USEC_PER_MINUTE),
        ("months", USEC_PER_MONTH),
        ("month", USEC_PER_MONTH),
        ("seconds", USEC_PER_SEC),
        ("second", USEC_PER_SEC),
        ("hours", USEC_PER_HOUR),
        ("hour", USEC_PER_HOUR),
        ("weeks", USEC_PER_WEEK),
        ("week", USEC_PER_WEEK),
        ("days", USEC_PER_DAY),
        ("day", USEC_PER_DAY),
        ("years", USEC_PER_YEAR),
        ("year", USEC_PER_YEAR),
        ("msec", USEC_PER_MSEC),
        ("usec", 1),
        ("µs", 1),
        ("min", USEC_PER_MINUTE),
        ("ms", USEC_PER_MSEC),
        ("us", 1),
        ("sec", USEC_PER_SEC),
        ("s", USEC_PER_SEC),
        ("m", USEC_PER_MINUTE),
        ("h", USEC_PER_HOUR),
        ("d", USEC_PER_DAY),
        ("w", USEC_PER_WEEK),
        ("y", USEC_PER_YEAR),
    ];

    // systemd's time-unit table is case-SENSITIVE for the single-letter `M`
    // (month) vs `m` (minute); the table below is matched case-insensitively
    // for convenience, so a bare capital `M` must be resolved to month here,
    // before it is lowercased into `m`. Longer capitalised units (`Month`)
    // still fall through to the case-insensitive match.
    if let Some(after) = s.strip_prefix('M')
        && (after.is_empty()
            || after.starts_with(' ')
            || after.starts_with(|c: char| c.is_ascii_digit()))
    {
        return Ok((USEC_PER_MONTH, 1));
    }

    let lower = s.to_lowercase();
    for &(suffix, mult) in units {
        if lower.starts_with(suffix) {
            let after = &s[suffix.len()..];
            if after.is_empty()
                || after.starts_with(' ')
                || after.starts_with(|c: char| c.is_ascii_digit())
            {
                return Ok((mult, suffix.len()));
            }
        }
    }

    // If no unit is given, assume seconds -- matching C `systemd-analyze
    // timespan` (parse_time's default unit), where e.g. `timespan 5` is 5 s,
    // not 5 us.
    if s.is_empty() || s.starts_with(|c: char| c.is_ascii_digit()) {
        return Ok((USEC_PER_SEC, 0));
    }

    Err(format!("Unknown time unit in: {s}"))
}

// CalendarSpec is provided by libsystemd::calendar_spec::CalendarSpec

// ── Timestamp parsing ─────────────────────────────────────────────────────

fn parse_timestamp(input: &str) -> Result<SystemTime, String> {
    let input = input.trim();

    match input.to_lowercase().as_str() {
        "now" => return Ok(SystemTime::now()),
        "today" => {
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_err(|e| e.to_string())?;
            let secs = now.as_secs();
            let day_start = secs - (secs % 86400);
            return Ok(UNIX_EPOCH + Duration::from_secs(day_start));
        }
        "yesterday" => {
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_err(|e| e.to_string())?;
            let secs = now.as_secs();
            let day_start = secs - (secs % 86400) - 86400;
            return Ok(UNIX_EPOCH + Duration::from_secs(day_start));
        }
        "tomorrow" => {
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_err(|e| e.to_string())?;
            let secs = now.as_secs();
            let day_start = secs - (secs % 86400) + 86400;
            return Ok(UNIX_EPOCH + Duration::from_secs(day_start));
        }
        "epoch" => return Ok(UNIX_EPOCH),
        _ => {}
    }

    // Relative: "+5min", "-2h"
    if let Some(rest) = input.strip_prefix('+') {
        let span = TimeSpan::parse(rest)?;
        return SystemTime::now()
            .checked_add(Duration::from_micros(span.usec))
            .ok_or_else(|| "Timestamp would overflow".to_string());
    }
    if let Some(rest) = input.strip_prefix('-') {
        let span = TimeSpan::parse(rest)?;
        return SystemTime::now()
            .checked_sub(Duration::from_micros(span.usec))
            .ok_or_else(|| "Timestamp would be before UNIX epoch".to_string());
    }

    // "N ago"
    if let Some(rest) = input.strip_suffix("ago") {
        let span = TimeSpan::parse(rest.trim())?;
        return SystemTime::now()
            .checked_sub(Duration::from_micros(span.usec))
            .ok_or_else(|| "Timestamp would be before UNIX epoch".to_string());
    }

    // "@EPOCH_SECONDS" with an optional fractional part ("@1700000000.5").
    if let Some(rest) = input.strip_prefix('@') {
        let rest = rest.trim();
        let (whole, frac) = rest.split_once('.').unwrap_or((rest, ""));
        let secs: u64 = whole
            .parse()
            .map_err(|_| format!("Invalid epoch timestamp: {rest}"))?;
        let micros = parse_fractional_micros(frac)
            .ok_or_else(|| format!("Invalid epoch timestamp: {rest}"))?;
        return UNIX_EPOCH
            .checked_add(Duration::from_secs(secs))
            .and_then(|t| t.checked_add(Duration::from_micros(micros)))
            .ok_or_else(|| format!("Invalid epoch timestamp: {rest}"));
    }

    // YYYY-MM-DD HH:MM:SS
    if let Some(ts) = try_parse_datetime(input) {
        return Ok(ts);
    }

    Err(format!("Failed to parse timestamp: {input}"))
}

/// Parse the fractional-seconds digits after a '.' into microseconds, matching
/// C's microsecond precision: pad or truncate to 6 digits (".5" -> 500000).
/// Returns None if the fraction contains a non-digit.
fn parse_fractional_micros(frac: &str) -> Option<u64> {
    if frac.is_empty() {
        return Some(0);
    }
    if !frac.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let digits: String = frac.chars().take(6).collect();
    format!("{digits:0<6}").parse().ok()
}

/// A bare 3-letter weekday abbreviation (case-insensitive), as C emits and
/// accepts at the front of a timestamp. A trailing comma is not accepted (C
/// rejects "Mon, ...").
fn is_weekday_abbrev(s: &str) -> bool {
    ["mon", "tue", "wed", "thu", "fri", "sat", "sun"]
        .iter()
        .any(|w| s.eq_ignore_ascii_case(w))
}

/// Today's date (UTC) as (year, month, day), used when a timestamp carries a
/// time but no date.
fn today_ymd() -> Option<(i64, u32, u32)> {
    let secs = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs() as i64;
    Some(civil_from_days(secs.div_euclid(86400)))
}

fn try_parse_datetime(input: &str) -> Option<SystemTime> {
    // Strip a trailing "UTC" zone token. We evaluate in UTC (there is no zone
    // database here), and without this the zone is glued onto the last time
    // field and silently parsed away: "23:59:59 UTC" -> seconds "59 UTC" -> 0.
    let input = input.trim();
    let input = match input.rsplit_once(' ') {
        Some((head, tz)) if tz.eq_ignore_ascii_case("UTC") => head.trim_end(),
        _ => input,
    };

    // Strip an optional leading weekday ("Mon 2024-01-01 ..."), which C emits
    // and accepts. C validates it against the date; remember it and reject a
    // mismatch once the date is known.
    let expected_dow = match input.split_once(' ') {
        Some((wd, _)) if is_weekday_abbrev(wd) => Some(wd),
        _ => None,
    };
    let input = match input.split_once(' ') {
        Some((wd, rest)) if is_weekday_abbrev(wd) => rest.trim_start(),
        _ => input,
    };

    let parts: Vec<&str> = input.splitn(2, [' ', 'T']).collect();

    let date_str: &str = parts.first().copied()?;

    // A date-less input that is just a time ("12:00:00", "01:02") means "today
    // at that time" in C. Detect a first token that is a time (has ':') rather
    // than a date and substitute today's date (UTC, as all of this is
    // UTC-evaluated).
    let (year, month, day, time_str): (i64, u32, u32, &str) =
        if parts.len() == 1 && date_str.contains(':') {
            let (y, mo, d) = today_ymd()?;
            (y, mo, d, date_str)
        } else {
            let date_parts: Vec<&str> = date_str.split('-').collect();
            if date_parts.len() != 3 {
                return None;
            }
            (
                date_parts[0].parse().ok()?,
                date_parts[1].parse().ok()?,
                date_parts[2].parse().ok()?,
                parts.get(1).copied().unwrap_or("00:00:00"),
            )
        };

    // Reject years outside C's accepted range. Below 1970 is before the epoch
    // (unrepresentable as a non-negative UNIX time) and above 9999 is C's
    // 4-digit-year limit; both also overflow the civil-date arithmetic below.
    if !(1970..=9999).contains(&year) || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }

    let time_parts: Vec<&str> = time_str.split(':').collect();
    let hour: u32 = time_parts.first().and_then(|s| s.parse().ok()).unwrap_or(0);
    let minute: u32 = time_parts.get(1).and_then(|s| s.parse().ok()).unwrap_or(0);
    // The seconds field may carry a fractional part ("07.500000"). Reject a
    // non-numeric seconds field (e.g. an unsupported zone) instead of silently
    // treating it as 0, which used to drop the seconds entirely.
    let (second, micros): (u32, u64) = match time_parts.get(2) {
        Some(s) => {
            let (whole, frac) = s.split_once('.').unwrap_or((s, ""));
            (whole.parse().ok()?, parse_fractional_micros(frac)?)
        }
        None => (0, 0),
    };

    if hour > 23 || minute > 59 || second > 60 {
        return None;
    }

    let days = days_from_civil(year, month, day);

    // Reject a leading weekday that does not match the date, as C does.
    if let Some(wd) = expected_dow {
        let dow = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"];
        let actual = dow[weekday_from_days(days) as usize % 7];
        if !wd.eq_ignore_ascii_case(actual) {
            return None;
        }
    }

    let secs = days as u64 * 86400 + hour as u64 * 3600 + minute as u64 * 60 + second as u64;

    Some(UNIX_EPOCH + Duration::from_secs(secs) + Duration::from_micros(micros))
}

/// Convert a civil date to days since UNIX epoch (Howard Hinnant algorithm).
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let m = if month <= 2 {
        month as i64 + 9
    } else {
        month as i64 - 3
    };
    let era = if y >= 0 { y / 400 } else { (y - 399) / 400 };
    let yoe = (y - era * 400) as u64;
    let doy = (153 * m as u64 + 2) / 5 + day as u64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe as i64 - 719468
}

/// Convert days since UNIX epoch to civil date.
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719468;
    let era = if z >= 0 {
        z / 146097
    } else {
        (z - 146096) / 146097
    };
    let doe = (z - era * 146097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (y, m as u32, d as u32)
}

/// Day of week from days since epoch (0=Thu, 1=Fri, ..., 6=Wed).
fn weekday_from_days(days: i64) -> u32 {
    days.rem_euclid(7) as u32
}

/// Format a SystemTime as a human-readable timestamp.
fn format_timestamp(t: SystemTime) -> String {
    let dur = t.duration_since(UNIX_EPOCH).unwrap_or_default();
    let total_secs = dur.as_secs();
    let days = (total_secs / 86400) as i64;
    let tod = total_secs % 86400;
    let hour = tod / 3600;
    let minute = (tod % 3600) / 60;
    let second = tod % 60;
    let (year, month, day) = civil_from_days(days);
    let wd = weekday_from_days(days);
    let dow = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"];
    let dow_name = dow[wd as usize % 7];
    format!(
        "{} {}-{:02}-{:02} {:02}:{:02}:{:02} UTC",
        dow_name, year, month, day, hour, minute, second
    )
}

// ── Boot timing data ──────────────────────────────────────────────────────

/// Read boot timing from /run/rust-systemd/boot-timing if available.
fn read_boot_timing() -> BootTiming {
    let mut bt = BootTiming::default();
    let path = Path::new("/run/rust-systemd/boot-timing");
    if let Ok(content) = fs::read_to_string(path) {
        for line in content.lines() {
            let line = line.trim();
            if let Some((key, val)) = line.split_once('=') {
                let val: u64 = match val.trim().parse() {
                    Ok(v) => v,
                    Err(_) => continue,
                };
                match key.trim() {
                    "firmware" => bt.firmware_us = Some(val),
                    "loader" => bt.loader_us = Some(val),
                    "kernel" => bt.kernel_us = Some(val),
                    "initrd" => bt.initrd_us = Some(val),
                    "userspace" => bt.userspace_us = Some(val),
                    "total" => bt.total_us = Some(val),
                    _ => {}
                }
            }
        }
    }
    // Try /proc/stat for kernel boot time as fallback
    if bt.kernel_us.is_none()
        && let Ok(content) = fs::read_to_string("/proc/stat")
    {
        for line in content.lines() {
            if let Some(rest) = line.strip_prefix("btime ")
                && let Ok(btime) = rest.trim().parse::<u64>()
                && let Ok(now) = SystemTime::now().duration_since(UNIX_EPOCH)
            {
                let uptime_s = now.as_secs().saturating_sub(btime);
                bt.kernel_us = Some(uptime_s * USEC_PER_SEC);
            }
        }
    }
    bt
}

/// Read per-unit timing data from /run/rust-systemd/timing/.
fn read_unit_timings() -> Vec<UnitTiming> {
    let dir = Path::new("/run/rust-systemd/timing");
    let mut timings = Vec::new();
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if let Ok(content) = fs::read_to_string(entry.path()) {
                let mut activating = None;
                let mut active = None;
                for line in content.lines() {
                    if let Some((k, v)) = line.split_once('=') {
                        let v: u64 = match v.trim().parse() {
                            Ok(x) => x,
                            Err(_) => continue,
                        };
                        match k.trim() {
                            "activating" => activating = Some(v),
                            "active" => active = Some(v),
                            _ => {}
                        }
                    }
                }
                if let (Some(a), Some(b)) = (activating, active) {
                    timings.push(UnitTiming {
                        name,
                        activating_us: a,
                        active_us: b,
                    });
                }
            }
        }
    }
    timings
}

// ── Condition evaluation ──────────────────────────────────────────────────

fn evaluate_condition(expr: &str) -> (bool, &'static str) {
    let (negated, key, value) = if let Some((k, v)) = expr.split_once('=') {
        let (neg, k) = if let Some(stripped) = k.strip_suffix('!') {
            (true, stripped)
        } else {
            (false, k)
        };
        (neg, k.trim(), v.trim())
    } else {
        return (false, "Invalid condition expression (expected KEY=VALUE)");
    };

    let result = match key {
        "ConditionPathExists" | "AssertPathExists" => {
            let (negate_path, path) = if let Some(p) = value.strip_prefix('!') {
                (true, p)
            } else {
                (false, value)
            };
            let exists = Path::new(path).exists();
            if negate_path { !exists } else { exists }
        }
        "ConditionPathIsDirectory" | "AssertPathIsDirectory" => {
            let (np, path) = if let Some(p) = value.strip_prefix('!') {
                (true, p)
            } else {
                (false, value)
            };
            let is_dir = Path::new(path).is_dir();
            if np { !is_dir } else { is_dir }
        }
        "ConditionPathIsSymbolicLink" | "AssertPathIsSymbolicLink" => {
            let (np, path) = if let Some(p) = value.strip_prefix('!') {
                (true, p)
            } else {
                (false, value)
            };
            let is_link = Path::new(path).is_symlink();
            if np { !is_link } else { is_link }
        }
        "ConditionFileIsExecutable" | "AssertFileIsExecutable" => {
            use std::os::unix::fs::PermissionsExt;
            let (np, path) = if let Some(p) = value.strip_prefix('!') {
                (true, p)
            } else {
                (false, value)
            };
            let is_exec = fs::metadata(path)
                .map(|m| m.permissions().mode() & 0o111 != 0)
                .unwrap_or(false);
            if np { !is_exec } else { is_exec }
        }
        "ConditionFileNotEmpty" | "AssertFileNotEmpty" => {
            let (np, path) = if let Some(p) = value.strip_prefix('!') {
                (true, p)
            } else {
                (false, value)
            };
            let not_empty = fs::metadata(path).map(|m| m.len() > 0).unwrap_or(false);
            if np { !not_empty } else { not_empty }
        }
        "ConditionDirectoryNotEmpty" | "AssertDirectoryNotEmpty" => {
            let (np, path) = if let Some(p) = value.strip_prefix('!') {
                (true, p)
            } else {
                (false, value)
            };
            let not_empty = fs::read_dir(path)
                .map(|mut d| d.next().is_some())
                .unwrap_or(false);
            if np { !not_empty } else { not_empty }
        }
        "ConditionVirtualization" | "AssertVirtualization" => {
            let detected = detect_virtualization();
            if value.is_empty() || value == "yes" {
                detected.is_some()
            } else if value == "no" {
                detected.is_none()
            } else {
                detected.as_deref() == Some(value)
            }
        }
        "ConditionHost" | "AssertHost" => {
            let hostname = hostname();
            hostname.as_deref() == Some(value)
        }
        "ConditionKernelCommandLine" | "AssertKernelCommandLine" => {
            let cmdline = fs::read_to_string("/proc/cmdline").unwrap_or_default();
            cmdline
                .split_whitespace()
                .any(|arg| arg == value || arg.starts_with(&format!("{value}=")))
        }
        "ConditionKernelVersion" | "AssertKernelVersion" => {
            // Compare /proc/sys/kernel/osrelease against an expression like
            // `>= 4.15`, `< 1.0`, `! < 4.0`.  An optional leading `!` inverts
            // the comparison.  Operators: `<`, `<=`, `=` / `==`, `!=` / `<>`,
            // `>=`, `>`.
            evaluate_kernel_version(value)
        }
        "ConditionEnvironment" | "AssertEnvironment" => {
            // Match an environment variable.  Format: NAME, NAME=VALUE, or
            // a leading `!` to invert.  Manager environment is the relevant
            // scope for analyze.
            let (np, val) = if let Some(p) = value.strip_prefix('!') {
                (true, p.trim())
            } else {
                (false, value)
            };
            let present = if let Some((k, v)) = val.split_once('=') {
                std::env::var(k).is_ok_and(|env_v| env_v == v)
            } else {
                std::env::var(val).is_ok()
            };
            if np { !present } else { present }
        }
        "ConditionACPower" | "AssertACPower" => {
            // Detect AC power via /sys/class/power_supply/AC*/online.
            // Without any AC adapter visible (typical in VMs), we treat the
            // condition as "true" (matches upstream's "ac power present"
            // assumption).  Negation via leading `!`.
            let (np, val) = if let Some(p) = value.strip_prefix('!') {
                (true, p.trim())
            } else {
                (false, value)
            };
            let on_ac = check_ac_power();
            let want = !matches!(val, "no" | "false" | "0");
            let result = on_ac == want;
            if np { !result } else { result }
        }
        "ConditionArchitecture" | "AssertArchitecture" => {
            let (np, want) = if let Some(p) = value.strip_prefix('!') {
                (true, p.trim())
            } else {
                (false, value)
            };
            let actual = std::env::consts::ARCH;
            // Map Rust's ARCH names to systemd's normalised names.
            let normalised = match actual {
                "x86_64" => "x86-64",
                "x86" => "x86",
                "aarch64" => "arm64",
                "arm" => "arm",
                "powerpc64" => "ppc64",
                other => other,
            };
            let result = normalised == want;
            if np { !result } else { result }
        }
        "ConditionFirstBoot" | "AssertFirstBoot" => {
            // C's condition_test_first_boot: compare the requested boolean to
            // in_first_boot() -- the $SYSTEMD_FIRST_BOOT override, else the
            // /run/systemd/first-boot flag PID 1 writes on a genuine first
            // boot. Deliberately not keyed off /etc/machine-id.
            match parse_boolean_c(value) {
                Some(want) => in_first_boot() == want,
                None => false,
            }
        }
        _ => {
            return (false, "Unknown condition type");
        }
    };

    let final_result = if negated { !result } else { result };
    if final_result {
        (true, "met")
    } else {
        (false, "not met")
    }
}

/// Parse a boolean the way C's `parse_boolean()` does (case-sensitive).
fn parse_boolean_c(s: &str) -> Option<bool> {
    match s.trim() {
        "1" | "yes" | "y" | "true" | "t" | "on" => Some(true),
        "0" | "no" | "n" | "false" | "f" | "off" => Some(false),
        _ => None,
    }
}

/// Whether this is a first boot, matching C's `in_first_boot()`: the
/// `$SYSTEMD_FIRST_BOOT` override, else the `/run/systemd/first-boot` flag that
/// PID 1 writes on a genuine first boot.
fn in_first_boot() -> bool {
    if let Ok(e) = std::env::var("SYSTEMD_FIRST_BOOT")
        && let Some(b) = parse_boolean_c(&e)
    {
        return b;
    }
    Path::new("/run/systemd/first-boot").exists()
}

/// Evaluate a `ConditionKernelVersion=` / `AssertKernelVersion=` expression.
///
/// `value` is the right-hand side, e.g. `>= 4.15`, `< 1.0`, `! < 4.0`.
/// A leading `!` inverts the result of the comparison.
fn evaluate_kernel_version(value: &str) -> bool {
    let value = value.trim();
    let (negate, rest) = if let Some(rest) = value.strip_prefix('!') {
        (true, rest.trim())
    } else {
        (false, value)
    };

    // Split on the first non-comparison-operator character to get OP and VERSION.
    // Operators: `<=`, `>=`, `==`, `!=`, `<>`, `<`, `>`, `=`.
    let (op, version) = if let Some(rest) = rest.strip_prefix("<=") {
        ("<=", rest.trim())
    } else if let Some(rest) = rest.strip_prefix(">=") {
        (">=", rest.trim())
    } else if let Some(rest) = rest.strip_prefix("==") {
        ("==", rest.trim())
    } else if let Some(rest) = rest.strip_prefix("!=") {
        ("!=", rest.trim())
    } else if let Some(rest) = rest.strip_prefix("<>") {
        ("!=", rest.trim())
    } else if let Some(rest) = rest.strip_prefix('<') {
        ("<", rest.trim())
    } else if let Some(rest) = rest.strip_prefix('>') {
        (">", rest.trim())
    } else if let Some(rest) = rest.strip_prefix('=') {
        ("==", rest.trim())
    } else {
        // No operator — treat the whole rest as a glob match against the version
        return matches_kernel_glob(rest, &kernel_release()) ^ negate;
    };

    let actual = kernel_release();
    let cmp = compare_kernel_versions(&actual, version);
    let result = match op {
        "<" => cmp < 0,
        "<=" => cmp <= 0,
        "==" => cmp == 0,
        "!=" => cmp != 0,
        ">=" => cmp >= 0,
        ">" => cmp > 0,
        _ => false,
    };
    if negate { !result } else { result }
}

fn kernel_release() -> String {
    fs::read_to_string("/proc/sys/kernel/osrelease")
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

fn matches_kernel_glob(pattern: &str, version: &str) -> bool {
    // Cheap glob: match `*` as wildcard, otherwise literal substring.
    if pattern.contains('*') {
        let parts: Vec<&str> = pattern.split('*').collect();
        let mut pos = 0usize;
        for (i, part) in parts.iter().enumerate() {
            if part.is_empty() {
                continue;
            }
            if i == 0 {
                if !version[pos..].starts_with(part) {
                    return false;
                }
                pos += part.len();
            } else {
                match version[pos..].find(part) {
                    Some(idx) => pos += idx + part.len(),
                    None => return false,
                }
            }
        }
        true
    } else {
        version.contains(pattern)
    }
}

/// Compare two version strings by numeric components.  Returns negative if
/// `a < b`, 0 if equal, positive if `a > b`.  Non-numeric prefixes/suffixes
/// are stripped — anything like `5.10.0-rc1` becomes `5.10.0` for comparison
/// purposes.
/// Compare two version strings using systemd's `strverscmp_improved`
/// (src/fundamental/string-util-fundamental.c). Segments are numeric or
/// alphabetic; `~` marks a pre-release (oldest), `-`/`^`/`.` are ordered
/// separators, numeric segments outrank alpha, leading zeros are ignored, and a
/// longer string is newer except when the extra part is `~`-prefixed. All other
/// characters are treated as separators. Returns -1 (a<b), 0 (a==b), 1 (a>b).
/// Used for both `compare-versions` and `ConditionKernelVersion=` ordering.
fn compare_kernel_versions(a: &str, b: &str) -> i32 {
    fn is_valid(c: u8) -> bool {
        c.is_ascii_digit() || c.is_ascii_alphabetic() || matches!(c, b'~' | b'-' | b'^' | b'.')
    }
    // Current byte, or NUL past the end (mirrors C's NUL-terminated scan).
    fn at(s: &[u8], k: usize) -> u8 {
        if k < s.len() { s[k] } else { 0 }
    }
    fn cmp<T: Ord>(x: T, y: T) -> i32 {
        (x > y) as i32 - (x < y) as i32
    }

    let a = a.as_bytes();
    let b = b.as_bytes();
    let mut i = 0;
    let mut j = 0;
    loop {
        // Drop leading invalid characters (treated as separators).
        while i < a.len() && !is_valid(a[i]) {
            i += 1;
        }
        while j < b.len() && !is_valid(b[j]) {
            j += 1;
        }

        // '~': a segment prefixed with it is the oldest.
        if at(a, i) == b'~' || at(b, j) == b'~' {
            let r = cmp(at(a, i) != b'~', at(b, j) != b'~');
            if r != 0 {
                return r;
            }
            i += 1;
            j += 1;
        }

        // If either reached the end, the longer one is newer (after the '~' check).
        if at(a, i) == 0 || at(b, j) == 0 {
            return cmp(at(a, i), at(b, j));
        }

        // Ordered separators: '-' (version/release), '^' (patched), '.' (point).
        for sep in [b'-', b'^', b'.'] {
            if at(a, i) == sep || at(b, j) == sep {
                let r = cmp(at(a, i) != sep, at(b, j) != sep);
                if r != 0 {
                    return r;
                }
                i += 1;
                j += 1;
            }
        }

        if at(a, i).is_ascii_digit() || at(b, j).is_ascii_digit() {
            // Numeric segments; an empty one is older than a numeric one.
            let mut ii = i;
            while ii < a.len() && a[ii].is_ascii_digit() {
                ii += 1;
            }
            let mut jj = j;
            while jj < b.len() && b[jj].is_ascii_digit() {
                jj += 1;
            }
            let r = cmp(i != ii, j != jj);
            if r != 0 {
                return r;
            }
            // Ignore leading zeros, then compare by length, then lexically.
            while i < ii && a[i] == b'0' {
                i += 1;
            }
            while j < jj && b[j] == b'0' {
                j += 1;
            }
            let r = cmp(ii - i, jj - j);
            if r != 0 {
                return r;
            }
            let r = cmp(&a[i..ii], &b[j..jj]);
            if r != 0 {
                return r;
            }
            i = ii;
            j = jj;
        } else {
            // Alphabetic segments compared lexically, then longer is newer.
            let mut ii = i;
            while ii < a.len() && a[ii].is_ascii_alphabetic() {
                ii += 1;
            }
            let mut jj = j;
            while jj < b.len() && b[jj].is_ascii_alphabetic() {
                jj += 1;
            }
            let n = (ii - i).min(jj - j);
            let r = cmp(&a[i..i + n], &b[j..j + n]);
            if r != 0 {
                return r;
            }
            let r = cmp(ii - i, jj - j);
            if r != 0 {
                return r;
            }
            i = ii;
            j = jj;
        }
    }
}

fn check_ac_power() -> bool {
    // Walk /sys/class/power_supply/* looking for an AC adapter that's online.
    if let Ok(entries) = fs::read_dir("/sys/class/power_supply") {
        for entry in entries.flatten() {
            let type_path = entry.path().join("type");
            if let Ok(t) = fs::read_to_string(&type_path)
                && t.trim() == "Mains"
            {
                let online = entry.path().join("online");
                if let Ok(o) = fs::read_to_string(&online)
                    && o.trim() == "1"
                {
                    return true;
                }
            }
        }
        // /sys/class/power_supply exists but no Mains adapter found:
        // assume on AC (likely a desktop or VM).
        return true;
    }
    // No power_supply subsystem at all (also typical of VMs): assume on AC.
    true
}

fn detect_virtualization() -> Option<String> {
    // Check /proc/cpuinfo for hypervisor flag
    if let Ok(cpuinfo) = fs::read_to_string("/proc/cpuinfo")
        && cpuinfo.contains("hypervisor")
    {
        // Try to identify the specific hypervisor
        if let Ok(dmi) = fs::read_to_string("/sys/class/dmi/id/product_name") {
            let name = dmi.trim().to_lowercase();
            if name.contains("kvm") || name.contains("qemu") {
                return Some("kvm".to_string());
            }
            if name.contains("virtualbox") {
                return Some("oracle".to_string());
            }
            if name.contains("vmware") {
                return Some("vmware".to_string());
            }
            if name.contains("cloud hypervisor") {
                return Some("kvm".to_string());
            }
            return Some("vm".to_string());
        }
        return Some("vm".to_string());
    }
    // Check for container
    if Path::new("/run/.containerenv").exists() {
        return Some("podman".to_string());
    }
    if Path::new("/.dockerenv").exists() {
        return Some("docker".to_string());
    }
    if let Ok(content) = fs::read_to_string("/proc/1/environ")
        && content.contains("container=")
    {
        return Some("container-other".to_string());
    }
    None
}

fn hostname() -> Option<String> {
    fs::read_to_string("/etc/hostname")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

// ── Unit paths ────────────────────────────────────────────────────────────

fn system_unit_paths() -> Vec<PathBuf> {
    vec![
        PathBuf::from("/etc/systemd/system.control"),
        PathBuf::from("/run/systemd/system.control"),
        PathBuf::from("/run/systemd/transient"),
        PathBuf::from("/run/systemd/generator.early"),
        PathBuf::from("/etc/systemd/system"),
        PathBuf::from("/etc/systemd/system.attached"),
        PathBuf::from("/run/systemd/system"),
        PathBuf::from("/run/systemd/system.attached"),
        PathBuf::from("/run/systemd/generator"),
        PathBuf::from("/usr/local/lib/systemd/system"),
        PathBuf::from("/usr/lib/systemd/system"),
        PathBuf::from("/run/systemd/generator.late"),
    ]
}

fn user_unit_paths() -> Vec<PathBuf> {
    let home = std::env::var("HOME").unwrap_or_default();
    let xdg_config = std::env::var("XDG_CONFIG_HOME").unwrap_or_else(|_| format!("{home}/.config"));
    let uid = fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("Uid:"))
                .and_then(|l| l.split_whitespace().nth(1))
                .and_then(|v| v.parse::<u32>().ok())
        })
        .unwrap_or(0);
    let xdg_runtime =
        std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| format!("/run/user/{}", uid));
    let xdg_data =
        std::env::var("XDG_DATA_HOME").unwrap_or_else(|_| format!("{home}/.local/share"));

    vec![
        PathBuf::from(format!("{xdg_config}/systemd/user.control")),
        PathBuf::from(format!("{xdg_runtime}/systemd/user.control")),
        PathBuf::from(format!("{xdg_runtime}/systemd/transient")),
        PathBuf::from(format!("{xdg_runtime}/systemd/generator.early")),
        PathBuf::from(format!("{xdg_config}/systemd/user")),
        PathBuf::from(format!("{xdg_config}/systemd/user.attached")),
        PathBuf::from("/etc/systemd/user"),
        PathBuf::from(format!("{xdg_runtime}/systemd/user")),
        PathBuf::from("/run/systemd/user"),
        PathBuf::from(format!("{xdg_runtime}/systemd/generator")),
        PathBuf::from(format!("{xdg_data}/systemd/user")),
        PathBuf::from("/usr/local/lib/systemd/user"),
        PathBuf::from("/usr/lib/systemd/user"),
        PathBuf::from(format!("{xdg_runtime}/systemd/generator.late")),
    ]
}

// ── Unit file verification ────────────────────────────────────────────────

fn verify_unit_file(path: &str) -> Vec<String> {
    let mut issues = Vec::new();
    let content = match fs::read_to_string(path) {
        Ok(c) => c,
        Err(e) => {
            issues.push(format!("{path}: Cannot open: {e}"));
            return issues;
        }
    };

    let mut has_unit_section = false;
    let mut has_service_section = false;
    let mut has_exec_start = false;
    let mut has_type = false;
    let mut service_type: Option<String> = None;
    let mut private_pids: Option<String> = None;
    let mut current_section = String::new();

    for (lineno, line) in content.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }

        if line.starts_with('[') && line.ends_with(']') {
            current_section = line[1..line.len() - 1].to_string();
            match current_section.as_str() {
                "Unit" => has_unit_section = true,
                "Service" => has_service_section = true,
                "Install" | "Socket" | "Timer" | "Mount" | "Automount" | "Swap" | "Path"
                | "Slice" | "Scope" => {}
                other => {
                    issues.push(format!(
                        "{path}:{}: Unknown section [{}]",
                        lineno + 1,
                        other
                    ));
                }
            }
            continue;
        }

        if !line.contains('=') {
            issues.push(format!(
                "{path}:{}: Line is not a key=value pair: {}",
                lineno + 1,
                line
            ));
            continue;
        }

        if let Some((key, val)) = line.split_once('=') {
            let key = key.trim();
            let val = val.trim();
            if current_section.as_str() == "Service" {
                if key == "ExecStart" {
                    has_exec_start = true;
                }
                if key == "Type" {
                    has_type = true;
                    service_type = Some(val.to_string());
                }
                if key == "PrivatePIDs" {
                    private_pids = Some(val.to_string());
                }
            }
        }
    }

    if path.ends_with(".service") {
        if !has_unit_section && !has_service_section {
            issues.push(format!("{path}: Missing [Unit] and [Service] sections"));
        }
        if has_service_section && !has_exec_start && !has_type {
            issues.push(format!(
                "{path}: Service has no ExecStart= and no Type= setting"
            ));
        }
        // PrivatePIDs=yes cannot be combined with Type=forking: the forked main
        // process cannot be tracked across the new PID namespace, so upstream
        // (service_verify) refuses to load such a unit.
        if has_service_section
            && matches!(private_pids.as_deref(), Some("yes" | "true" | "1" | "on"))
            && service_type.as_deref() == Some("forking")
        {
            issues.push(format!(
                "{path}: Service type forking is not compatible with PrivatePIDs=yes"
            ));
        }
    }

    if issues.is_empty() {
        issues.push(format!("{path}: OK"));
    }

    issues
}

// ── Main ──────────────────────────────────────────────────────────────────

/// Exit successfully when our stdout consumer closes the pipe early, e.g.
/// `systemd-analyze timespan 1us | grep -q 1us` under `set -o pipefail`: grep
/// exits after the first match and closes the pipe, so any further write from
/// us hits EPIPE. Rust ignores SIGPIPE by default, turning such a write into a
/// panic ("failed printing to stdout: Broken pipe") and a non-zero exit that
/// pipefail then reports as a failure. The C tools finish with status 0 here
/// (their buffered output flushes in a single write before the reader leaves),
/// so match that observable behaviour with a clean, successful exit.
extern "C" fn exit_on_sigpipe(_sig: libc::c_int) {
    // _exit is async-signal-safe; process::exit()/exit() is not.
    unsafe { libc::_exit(0) }
}

fn main() {
    // SAFETY: installing a signal handler at startup, before spawning threads.
    unsafe {
        libc::signal(
            libc::SIGPIPE,
            exit_on_sigpipe as extern "C" fn(libc::c_int) as libc::sighandler_t,
        );
    }
    let cli = Cli::parse();

    match cli.command {
        None | Some(Command::Time) => cmd_time(),
        Some(Command::Blame { .. }) => cmd_blame(),
        Some(Command::CriticalChain { ref units, .. }) => cmd_critical_chain(units),
        Some(Command::Dot {
            ref patterns,
            require,
            order,
            ref from_pattern,
            ref to_pattern,
        }) => cmd_dot(patterns, require, order, from_pattern, to_pattern),
        Some(Command::Calendar {
            ref expressions,
            iterations,
            ref base_time,
        }) => cmd_calendar(expressions, iterations, base_time.as_deref()),
        Some(Command::Timespan { ref expressions }) => cmd_timespan(expressions),
        Some(Command::Timestamp { ref expressions }) => cmd_timestamp(expressions),
        Some(Command::CompareVersions { ref args }) => cmd_compare_versions(args),
        Some(Command::Verify { ref files, .. }) => cmd_verify(files),
        Some(Command::Condition {
            ref expressions,
            ref unit,
        }) => cmd_condition(expressions, unit.as_deref()),
        Some(Command::UnitPaths) => cmd_unit_paths(cli.user),
        Some(Command::LogLevel { ref level }) => cmd_log_level(level),
        Some(Command::LogTarget { ref target }) => cmd_log_target(target),
        Some(Command::ServiceWatchdogs { ref state }) => cmd_service_watchdogs(state),
        Some(Command::GetLogLevel) => cmd_log_level(&None),
        Some(Command::SetLogLevel { ref level }) => cmd_log_level(&Some(level.clone())),
        Some(Command::GetLogTarget) => cmd_log_target(&None),
        Some(Command::SetLogTarget { ref target }) => cmd_log_target(&Some(target.clone())),
        Some(Command::Security { ref units, .. }) => cmd_security(units),
        Some(Command::Plot) => cmd_plot(),
        Some(Command::InspectElf { ref files }) => cmd_inspect_elf(files),
        Some(Command::Fdstore { ref unit, ref json }) => cmd_fdstore(unit, json.as_deref()),
        Some(Command::ImagePolicy { ref policies }) => cmd_image_policy(policies),
        Some(Command::Pcrs) => cmd_pcrs(),
        Some(Command::Srk) => cmd_srk(),
        Some(Command::CatConfig { ref items, tldr }) => cmd_cat_config(items, tldr),
        Some(Command::UnitFiles { ref patterns }) => cmd_unit_files(patterns, cli.user),
        Some(Command::ExitStatus { ref statuses }) => cmd_exit_status(statuses),
        Some(Command::Capability {
            ref capabilities,
            mask,
        }) => cmd_capability(capabilities, mask),
        Some(Command::Architectures {
            ref architectures,
            ref json,
        }) => cmd_architectures(architectures, json.as_deref()),
        Some(Command::Filesystems { ref filesystems }) => cmd_filesystems(filesystems),
        Some(Command::SyscallFilter {
            ref syscall_filters,
        }) => cmd_syscall_filter(syscall_filters),
        Some(Command::TransientSettings { ref properties }) => cmd_transient_settings(properties),
    }
}

fn cmd_time() {
    let bt = read_boot_timing();

    println!("Startup finished in:");
    if let Some(k) = bt.kernel_us {
        println!("  kernel: {}", format_usec(k));
    }
    if let Some(i) = bt.initrd_us {
        println!("  initrd: {}", format_usec(i));
    }
    if let Some(u) = bt.userspace_us {
        println!("  userspace: {}", format_usec(u));
    }

    // If we have nothing from our timing file, try /proc/uptime
    if bt.kernel_us.is_none()
        && bt.initrd_us.is_none()
        && bt.userspace_us.is_none()
        && let Ok(content) = fs::read_to_string("/proc/uptime")
        && let Some(uptime_str) = content.split_whitespace().next()
        && let Ok(uptime_s) = uptime_str.parse::<f64>()
    {
        let uptime_us = (uptime_s * USEC_PER_SEC as f64) as u64;
        println!(
            "  (system running for {}; no detailed timing available)",
            format_usec(uptime_us)
        );
    }

    if let Some(t) = bt.total_us {
        println!("  total: {}", format_usec(t));
    }
}

fn cmd_blame() {
    let mut timings = read_unit_timings();

    if timings.is_empty() {
        // No timing data; show a message
        println!("No unit timing data available.");
        println!("(Boot timing data is written to /run/rust-systemd/timing/)");
        return;
    }

    timings.sort_by_key(|b| std::cmp::Reverse(b.duration_us()));

    for t in &timings {
        let dur = t.duration_us();
        println!("{:>10} {}", format_usec(dur), t.name);
    }
}

fn cmd_critical_chain(units: &[String]) {
    let target = if units.is_empty() {
        "default.target"
    } else {
        &units[0]
    };

    let timings = read_unit_timings();
    if timings.is_empty() {
        println!("The time when unit became active or started is not known.");
        println!("(No timing data in /run/rust-systemd/timing/)");
        return;
    }

    println!("The time when unit became active or started is printed after the \"@\" character.");
    println!("The time the unit took to start is printed after the \"+\" character.");
    println!();
    println!("{target}");

    // Find the target and its dependencies (simplified: just show sorted by activation time)
    let mut sorted = timings.clone();
    sorted.sort_by_key(|t| t.active_us);

    for t in sorted.iter().rev().take(10) {
        println!(
            "  {} @{} +{}",
            t.name,
            format_usec(t.activating_us),
            format_usec(t.duration_us())
        );
    }
}

fn cmd_dot(
    _patterns: &[String],
    _require: bool,
    _order: bool,
    _from_pattern: &[String],
    _to_pattern: &[String],
) {
    // Read unit files from standard paths and generate dot output
    println!("digraph systemd {{");
    println!("  rankdir=LR;");
    println!("  node [shape=box];");

    let search_paths = system_unit_paths();
    for dir in &search_paths {
        if let Ok(entries) = fs::read_dir(dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if !path.is_file() {
                    continue;
                }
                let unit_name = entry.file_name().to_string_lossy().to_string();
                if let Ok(content) = fs::read_to_string(&path) {
                    for line in content.lines() {
                        let line = line.trim();
                        for prefix in &[
                            "Requires=",
                            "Wants=",
                            "After=",
                            "Before=",
                            "BindsTo=",
                            "PartOf=",
                            "Conflicts=",
                        ] {
                            if let Some(deps) = line.strip_prefix(prefix) {
                                let style = match *prefix {
                                    "Requires=" | "BindsTo=" => "bold",
                                    "Wants=" => "dashed",
                                    "After=" | "Before=" => "dotted",
                                    "Conflicts=" => "bold,color=red",
                                    "PartOf=" => "bold,color=blue",
                                    _ => "",
                                };
                                for dep in deps.split_whitespace() {
                                    println!(
                                        "  \"{}\" -> \"{}\" [style={}];",
                                        unit_name, dep, style
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    println!("}}");
}

fn cmd_calendar(expressions: &[String], iterations: u32, base_time: Option<&str>) {
    if expressions.is_empty() {
        eprintln!("No calendar expression specified.");
        process::exit(1);
    }

    // Resolve the base time — defaults to "now" if unspecified.  Any parse
    // failure (e.g. `--base-time=never`) must exit non-zero to match
    // upstream's TEST-65-ANALYZE expectation.
    let base_now = match base_time {
        Some(bt) => match parse_timestamp(bt) {
            Ok(t) => t,
            Err(e) => {
                eprintln!("Failed to parse base time '{}': {}", bt, e);
                process::exit(1);
            }
        },
        None => SystemTime::now(),
    };

    for expr in expressions {
        match CalendarSpec::parse(expr) {
            Ok(spec) => {
                // C only prints the original form when it differs from the
                // normalized form (analyze-calendar.c), so an already-normalized
                // spec shows just the normalized line.
                let normalized = spec.normalized();
                if spec.original != normalized {
                    println!("  Original form: {}", spec.original);
                }
                println!("Normalized form: {normalized}");

                if iterations > 0 {
                    let now = base_now;
                    let mut ref_dt = CalendarSpec::system_time_to_datetime(now);
                    // Start from one second after now for "next" semantics
                    ref_dt = ref_dt.add_second();

                    for i in 0..iterations {
                        if let Some(next) = spec.next_elapse(ref_dt) {
                            let next_unix = CalendarSpec::datetime_to_unix(&next);
                            // Match C's right-aligned labels: "Next elapse" and
                            // "Iteration #N" both pad to a 15-column field.
                            let label = if i == 0 {
                                format!("{:>15}", "Next elapse")
                            } else {
                                format!("{:>15}", format!("Iteration #{}", i + 1))
                            };

                            // Format as a human-readable UTC timestamp
                            let weekday_name =
                                match libsystemd::calendar_spec::weekday_from_datetime(&next) {
                                    0 => "Mon",
                                    1 => "Tue",
                                    2 => "Wed",
                                    3 => "Thu",
                                    4 => "Fri",
                                    5 => "Sat",
                                    6 => "Sun",
                                    _ => "???",
                                };
                            println!(
                                "{}: {} {:04}-{:02}-{:02} {:02}:{:02}:{:02} UTC",
                                label,
                                weekday_name,
                                next.year,
                                next.month,
                                next.day,
                                next.hour,
                                next.minute,
                                next.second,
                            );

                            // Compute relative time from now
                            let now_unix = CalendarSpec::datetime_to_unix(
                                &CalendarSpec::system_time_to_datetime(now),
                            );
                            let diff = next_unix - now_unix;
                            if diff > 0 && i == 0 {
                                let d = Duration::from_secs(diff as u64);
                                println!("       From now: {}", format_relative_duration(d));
                            }

                            // Next iteration starts one second after this elapse
                            ref_dt = next.add_second();
                        } else {
                            if i == 0 {
                                println!("    Next elapse: never");
                            }
                            break;
                        }
                    }
                }
                println!();
            }
            Err(e) => {
                eprintln!("Failed to parse calendar expression '{}': {}", expr, e);
                process::exit(1);
            }
        }
    }
}

fn format_relative_duration(d: Duration) -> String {
    let total_secs = d.as_secs();
    if total_secs == 0 {
        return "now".to_string();
    }
    let days = total_secs / 86400;
    let hours = (total_secs % 86400) / 3600;
    let minutes = (total_secs % 3600) / 60;
    let seconds = total_secs % 60;
    let mut parts = Vec::new();
    if days > 0 {
        parts.push(format!("{}day", days));
    }
    if hours > 0 {
        parts.push(format!("{}h", hours));
    }
    if minutes > 0 {
        parts.push(format!("{}min", minutes));
    }
    if seconds > 0 || parts.is_empty() {
        parts.push(format!("{}s", seconds));
    }
    parts.join(" ") + " left"
}

fn cmd_timespan(expressions: &[String]) {
    if expressions.is_empty() {
        eprintln!("No time span expression specified.");
        process::exit(1);
    }

    for (i, expr) in expressions.iter().enumerate() {
        match TimeSpan::parse(expr) {
            Ok(span) => {
                // C's verb_timespan prints a vertical table with the fields
                // right-aligned to the widest label ("Original"): the raw input,
                // the microseconds, then the human-readable form. Multiple inputs
                // are separated by a blank line (none trails the last).
                if i > 0 {
                    println!();
                }
                println!("Original: {expr}");
                println!("      μs: {}", span.usec);
                println!("   Human: {}", format_timespan_full(span.usec, 1));
            }
            Err(e) => {
                eprintln!("Failed to parse time span '{}': {}", expr, e);
                process::exit(1);
            }
        }
    }
}

/// Compare two version strings using `compare_kernel_versions` (the same
/// numeric-component compare used for `ConditionKernelVersion=`).  With an
/// operator (`lt`, `le`, `eq`, `ne`, `ge`, `gt`) exit 0 when the comparison
/// holds, otherwise exit non-zero.  Without an operator print one of
/// `<` / `==` / `>` and exit 0.
///
/// Empty version strings sort below all non-empty strings (matching upstream
/// `systemd-analyze compare-versions` semantics).
fn cmd_compare_versions(args: &[String]) {
    fn compare_versions(a: &str, b: &str) -> i32 {
        match (a.is_empty(), b.is_empty()) {
            (true, true) => 0,
            (true, false) => -1,
            (false, true) => 1,
            (false, false) => compare_kernel_versions(a, b),
        }
    }

    match args.len() {
        2 => {
            let cmp = compare_versions(&args[0], &args[1]);
            let sym = match cmp.signum() {
                -1 => "<",
                0 => "==",
                _ => ">",
            };
            println!("{} {} {}", args[0], sym, args[1]);
            // The exit status encodes the relation, matching C systemd-analyze:
            // 0 when equal, 11 when a > b, 12 when a < b.
            match cmp.signum() {
                -1 => process::exit(12),
                1 => process::exit(11),
                _ => {}
            }
        }
        3 => {
            let cmp = compare_versions(&args[0], &args[2]);
            let result = match args[1].as_str() {
                "lt" | "<" => cmp < 0,
                "le" | "<=" => cmp <= 0,
                "eq" | "==" | "=" => cmp == 0,
                "ne" | "!=" | "<>" => cmp != 0,
                "ge" | ">=" => cmp >= 0,
                "gt" | ">" => cmp > 0,
                other => {
                    eprintln!("Unknown operator: {other}");
                    process::exit(1);
                }
            };
            if !result {
                process::exit(1);
            }
        }
        _ => {
            eprintln!("compare-versions: expects 2 or 3 arguments");
            process::exit(1);
        }
    }
}

fn cmd_timestamp(expressions: &[String]) {
    if expressions.is_empty() {
        eprintln!("No timestamp expression specified.");
        process::exit(1);
    }

    for (i, expr) in expressions.iter().enumerate() {
        match parse_timestamp(expr) {
            Ok(ts) => {
                let dur = ts.duration_since(UNIX_EPOCH).unwrap_or_default();
                // C `format_timestamp` renders time 0 as "-" (an unset stamp).
                let normalized = if dur.is_zero() {
                    "-".to_string()
                } else {
                    format_timestamp(ts)
                };
                // Multiple inputs are separated by a blank line (none trails).
                if i > 0 {
                    println!();
                }
                println!("  Original form: {expr}");
                println!("Normalized form: {normalized}");
                // C prints the "(in UTC)" line only when the normalized form is
                // rendered in a non-UTC local zone (to also show the UTC value).
                // We currently render the normalized form in UTC, so it is
                // redundant and omitted, matching C under TZ=UTC.
                if !normalized.ends_with(" UTC") && normalized != "-" {
                    println!("       (in UTC): {normalized}");
                }
                let micros = dur.subsec_micros();
                if micros == 0 {
                    println!("   UNIX seconds: @{}", dur.as_secs());
                } else {
                    println!("   UNIX seconds: @{}.{:06}", dur.as_secs(), micros);
                }
                let from_now = if let Ok(d) = ts.duration_since(SystemTime::now()) {
                    format!("in {}", format_usec(d.as_micros() as u64))
                } else if let Ok(d) = SystemTime::now().duration_since(ts) {
                    format!("{} ago", format_usec(d.as_micros() as u64))
                } else {
                    "now".to_string()
                };
                println!("      From now: {from_now}");
            }
            Err(e) => {
                eprintln!("Failed to parse timestamp '{}': {}", expr, e);
                process::exit(1);
            }
        }
    }
}

fn cmd_verify(files: &[String]) {
    if files.is_empty() {
        eprintln!("No unit files specified.");
        process::exit(1);
    }

    let mut any_error = false;
    for file in files {
        let issues = verify_unit_file(file);
        for issue in &issues {
            if !issue.ends_with(": OK") {
                any_error = true;
            }
            println!("{issue}");
        }
    }

    if any_error {
        process::exit(1);
    }
}

fn cmd_condition(expressions: &[String], unit: Option<&str>) {
    let mut all_exprs: Vec<String> = Vec::new();

    if let Some(unit_name) = unit {
        // Read conditions and asserts from the unit file
        let unit_exprs = read_unit_conditions(unit_name);
        if unit_exprs.is_empty() {
            eprintln!("No conditions or asserts found in unit {unit_name}");
            process::exit(1);
        }
        all_exprs.extend(unit_exprs);
    }
    all_exprs.extend(expressions.iter().cloned());

    if all_exprs.is_empty() {
        eprintln!("No condition expressions specified.");
        process::exit(1);
    }

    let mut all_met = true;
    for expr in &all_exprs {
        // Prefer libsystemd's complete evaluator (the same one PID 1 uses), so
        // every condition type it models is handled consistently. Fall back to
        // the local evaluator for the few it does not (notably KernelVersion).
        let (met, reason) = match libsystemd::units::evaluate_condition_spec(expr) {
            Some(met) => (met, if met { "met" } else { "not met" }),
            None => evaluate_condition(expr),
        };
        let status = if met { "met" } else { "not met" };
        println!("{expr}: {status} ({reason})");
        if !met {
            all_met = false;
        }
    }

    if !all_met {
        process::exit(1);
    }
}

/// Read Condition*= and Assert*= lines from a unit file, searching unit paths.
fn read_unit_conditions(unit_name: &str) -> Vec<String> {
    let paths = system_unit_paths();
    let mut conditions = Vec::new();

    let is_condition_line = |line: &str| {
        (line.starts_with("Condition") || line.starts_with("Assert")) && line.contains('=')
    };

    // Find the unit file
    for dir in &paths {
        let unit_path = dir.join(unit_name);
        if unit_path.is_file() {
            if let Ok(content) = fs::read_to_string(&unit_path) {
                for line in content.lines() {
                    let line = line.trim();
                    if is_condition_line(line) {
                        conditions.push(line.to_string());
                    }
                }
            }
            break;
        }
    }

    // Also check drop-in directories
    let dropin_dir_name = format!("{unit_name}.d");
    for dir in &paths {
        let dropin_dir = dir.join(&dropin_dir_name);
        if dropin_dir.is_dir()
            && let Ok(entries) = fs::read_dir(&dropin_dir)
        {
            let mut conf_files: Vec<_> = entries
                .filter_map(|e| e.ok())
                .filter(|e| e.path().extension().is_some_and(|ext| ext == "conf"))
                .collect();
            conf_files.sort_by_key(|e| e.file_name());
            for entry in conf_files {
                if let Ok(content) = fs::read_to_string(entry.path()) {
                    for line in content.lines() {
                        let line = line.trim();
                        if is_condition_line(line) {
                            conditions.push(line.to_string());
                        }
                    }
                }
            }
        }
    }

    conditions
}

fn cmd_unit_paths(user_mode: bool) {
    let paths = if user_mode {
        user_unit_paths()
    } else {
        system_unit_paths()
    };

    for p in &paths {
        println!("{}", p.display());
    }
}

fn cmd_cat_config(items: &[String], tldr: bool) {
    // Config search paths (highest to lowest priority)
    let search_dirs = ["/etc", "/run", "/usr/local/lib", "/usr/lib"];

    for item in items {
        // If it's an absolute path, just cat it
        let paths_to_try: Vec<PathBuf> = if item.starts_with('/') {
            vec![PathBuf::from(item)]
        } else {
            search_dirs
                .iter()
                .map(|dir| PathBuf::from(dir).join(item))
                .collect()
        };

        let mut found = false;
        for path in &paths_to_try {
            if path.is_file() {
                found = true;
                // Resolve symlinks for the comment header
                let resolved = fs::canonicalize(path).unwrap_or_else(|_| path.clone());
                if resolved != *path {
                    println!("# {} -> {}", path.display(), resolved.display());
                } else {
                    println!("# {}", path.display());
                }
                if let Ok(content) = fs::read_to_string(path) {
                    if tldr {
                        for line in content.lines() {
                            let trimmed = line.trim();
                            if !trimmed.is_empty()
                                && !trimmed.starts_with('#')
                                && !trimmed.starts_with(';')
                            {
                                println!("{line}");
                            }
                        }
                    } else {
                        print!("{content}");
                        if !content.ends_with('\n') {
                            println!();
                        }
                    }
                }
            }

            // Also check for .d/ drop-in directory
            let dropin_dir = PathBuf::from(format!("{}.d", path.display()));
            if dropin_dir.is_dir()
                && let Ok(entries) = fs::read_dir(&dropin_dir)
            {
                let mut conf_files: Vec<_> = entries
                    .filter_map(|e| e.ok())
                    .filter(|e| e.path().extension().is_some_and(|ext| ext == "conf"))
                    .collect();
                conf_files.sort_by_key(|e| e.file_name());
                for entry in conf_files {
                    found = true;
                    let p = entry.path();
                    let resolved = fs::canonicalize(&p).unwrap_or_else(|_| p.clone());
                    if resolved != p {
                        println!("\n# {} -> {}", p.display(), resolved.display());
                    } else {
                        println!("\n# {}", p.display());
                    }
                    if let Ok(content) = fs::read_to_string(&p) {
                        if tldr {
                            for line in content.lines() {
                                let trimmed = line.trim();
                                if !trimmed.is_empty()
                                    && !trimmed.starts_with('#')
                                    && !trimmed.starts_with(';')
                                {
                                    println!("{line}");
                                }
                            }
                        } else {
                            print!("{content}");
                            if !content.ends_with('\n') {
                                println!();
                            }
                        }
                    }
                }
            }
        }

        if !found {
            // Not an error — C systemd also silently skips missing configs
        }
    }
}

fn cmd_unit_files(patterns: &[String], user_mode: bool) {
    let paths = if user_mode {
        user_unit_paths()
    } else {
        system_unit_paths()
    };

    let unit_suffixes = [
        ".service",
        ".socket",
        ".target",
        ".mount",
        ".automount",
        ".swap",
        ".timer",
        ".path",
        ".slice",
        ".scope",
        ".device",
    ];

    let matches_pattern = |name: &str, patterns: &[String]| -> bool {
        if patterns.is_empty() {
            return true;
        }
        for pat in patterns {
            if pat == "*" || simple_glob_match(pat, name) {
                return true;
            }
        }
        false
    };

    for dir in &paths {
        if let Ok(entries) = fs::read_dir(dir) {
            for entry in entries.filter_map(|e| e.ok()) {
                let name = entry.file_name();
                let name_str = name.to_string_lossy();
                if !unit_suffixes.iter().any(|s| name_str.ends_with(s)) {
                    continue;
                }
                if matches_pattern(&name_str, patterns) {
                    println!("ids: {} \u{2192} {}", name_str, entry.path().display());
                }
            }
        }
    }
}

/// Simple glob matching supporting * and ? wildcards.
fn simple_glob_match(pattern: &str, text: &str) -> bool {
    let pat: Vec<char> = pattern.chars().collect();
    let txt: Vec<char> = text.chars().collect();
    glob_match_inner(&pat, &txt)
}

fn glob_match_inner(pat: &[char], txt: &[char]) -> bool {
    if pat.is_empty() {
        return txt.is_empty();
    }
    match pat[0] {
        '*' => {
            // Try matching * with 0..n characters
            for i in 0..=txt.len() {
                if glob_match_inner(&pat[1..], &txt[i..]) {
                    return true;
                }
            }
            false
        }
        '?' => !txt.is_empty() && glob_match_inner(&pat[1..], &txt[1..]),
        c => !txt.is_empty() && txt[0] == c && glob_match_inner(&pat[1..], &txt[1..]),
    }
}

fn cmd_log_level(level: &Option<String>) {
    // Try to communicate with PID 1 via control socket
    let socket_path = "/run/systemd/rust-systemd-notify/control.socket";

    match level {
        Some(l) => {
            // Strip surrounding quotes (test scripts may pass e.g. '"debug"')
            let l = l.trim_matches('"').trim_matches('\'');
            // Validate the level
            match l.to_lowercase().as_str() {
                "emerg" | "alert" | "crit" | "err" | "warning" | "notice" | "info" | "debug" => {}
                _ => {
                    eprintln!("Invalid log level: {l}");
                    process::exit(1);
                }
            }

            // Send log-level command to PID 1
            if let Ok(mut stream) = std::os::unix::net::UnixStream::connect(socket_path) {
                use std::io::Write;
                let request = format!(
                    r#"{{"jsonrpc":"2.0","method":"log-level","params":"{}"}}"#,
                    l
                );
                let _ = stream.write_all(request.as_bytes());
                let _ = stream.shutdown(std::net::Shutdown::Write);
                // Read response (we don't need to check it for set operations)
                let _resp: Result<serde_json::Value, _> = serde_json::from_reader(&mut stream);
            } else {
                // Fallback: write directly (works if we have permissions)
                let _ = fs::create_dir_all("/run/rust-systemd");
                let _ = fs::write("/run/rust-systemd/log-level", l);
            }
        }
        None => {
            // Query current level — try control socket first, then file
            if let Ok(mut stream) = std::os::unix::net::UnixStream::connect(socket_path) {
                use std::io::Write;
                let request = r#"{"jsonrpc":"2.0","method":"log-level","id":1}"#;
                let _ = stream.write_all(request.as_bytes());
                let _ = stream.shutdown(std::net::Shutdown::Write);
                if let Ok(resp) = serde_json::from_reader::<_, serde_json::Value>(&mut stream)
                    && let Some(result) = resp.get("result").and_then(|v| v.as_str())
                {
                    println!("{result}");
                    return;
                }
            }
            // Fallback
            if let Ok(level) = fs::read_to_string("/run/rust-systemd/log-level") {
                println!("{}", level.trim());
            } else {
                println!("info");
            }
        }
    }
}

fn cmd_log_target(target: &Option<String>) {
    let socket_path = "/run/systemd/rust-systemd-notify/control.socket";
    match target {
        Some(t) => {
            if let Ok(mut stream) = std::os::unix::net::UnixStream::connect(socket_path) {
                use std::io::Write;
                let request = format!(
                    r#"{{"jsonrpc":"2.0","method":"log-target","params":"{}"}}"#,
                    t
                );
                let _ = stream.write_all(request.as_bytes());
                let _ = stream.shutdown(std::net::Shutdown::Write);
                let _resp: Result<serde_json::Value, _> = serde_json::from_reader(&mut stream);
            } else {
                let _ = fs::create_dir_all("/run/rust-systemd");
                let _ = fs::write("/run/rust-systemd/log-target", t);
            }
        }
        None => {
            if let Ok(mut stream) = std::os::unix::net::UnixStream::connect(socket_path) {
                use std::io::Write;
                let request = r#"{"jsonrpc":"2.0","method":"log-target","id":1}"#;
                let _ = stream.write_all(request.as_bytes());
                let _ = stream.shutdown(std::net::Shutdown::Write);
                if let Ok(resp) = serde_json::from_reader::<_, serde_json::Value>(&mut stream)
                    && let Some(result) = resp.get("result").and_then(|v| v.as_str())
                {
                    println!("{result}");
                    return;
                }
            }
            if let Ok(target) = fs::read_to_string("/run/rust-systemd/log-target") {
                println!("{}", target.trim());
            } else {
                println!("journal-or-kmsg");
            }
        }
    }
}

fn cmd_service_watchdogs(state: &Option<String>) {
    let socket_path = "/run/systemd/rust-systemd-notify/control.socket";
    match state {
        Some(s) => {
            if let Ok(mut stream) = std::os::unix::net::UnixStream::connect(socket_path) {
                use std::io::Write;
                let request = format!(
                    r#"{{"jsonrpc":"2.0","method":"service-watchdogs","params":"{}"}}"#,
                    s
                );
                let _ = stream.write_all(request.as_bytes());
                let _ = stream.shutdown(std::net::Shutdown::Write);
                let _resp: Result<serde_json::Value, _> = serde_json::from_reader(&mut stream);
            } else {
                let _ = fs::create_dir_all("/run/rust-systemd");
                let _ = fs::write("/run/rust-systemd/service-watchdogs", s);
            }
        }
        None => {
            if let Ok(mut stream) = std::os::unix::net::UnixStream::connect(socket_path) {
                use std::io::Write;
                let request = r#"{"jsonrpc":"2.0","method":"service-watchdogs","id":1}"#;
                let _ = stream.write_all(request.as_bytes());
                let _ = stream.shutdown(std::net::Shutdown::Write);
                if let Ok(resp) = serde_json::from_reader::<_, serde_json::Value>(&mut stream)
                    && let Some(result) = resp.get("result").and_then(|v| v.as_str())
                {
                    println!("{result}");
                    return;
                }
            }
            if let Ok(val) = fs::read_to_string("/run/rust-systemd/service-watchdogs") {
                println!("{}", val.trim());
            } else {
                println!("yes");
            }
        }
    }
}

fn cmd_security(units: &[String]) {
    if units.is_empty() {
        println!("UNIT                                 EXPOSURE PREDICATE HAPPY");
        println!("No units specified and service enumeration not yet implemented.");
        return;
    }

    for unit in units {
        // Basic security assessment — check for obvious concerns
        let path = find_unit_file(unit);
        match path {
            Some(p) => {
                let content = fs::read_to_string(&p).unwrap_or_default();
                let mut score: f64 = 10.0; // Start at max exposure

                // Check for security hardening directives
                let hardening: &[(&str, f64)] = &[
                    ("ProtectSystem=", -1.0),
                    ("ProtectHome=", -1.0),
                    ("PrivateTmp=", -0.5),
                    ("NoNewPrivileges=", -0.5),
                    ("PrivateDevices=", -0.5),
                    ("ProtectKernelTunables=", -0.5),
                    ("ProtectKernelModules=", -0.5),
                    ("ProtectControlGroups=", -0.5),
                    ("RestrictSUIDSGID=", -0.5),
                    ("MemoryDenyWriteExecute=", -0.5),
                    ("RestrictNamespaces=", -0.5),
                    ("RestrictRealtime=", -0.5),
                    ("LockPersonality=", -0.5),
                    ("DynamicUser=", -1.0),
                    ("CapabilityBoundingSet=", -0.5),
                    ("SystemCallFilter=", -1.0),
                ];

                for (directive, adjustment) in hardening {
                    if content.contains(directive) {
                        score += adjustment;
                    }
                }

                // Penalize for running as root
                if content.contains("User=root")
                    || (!content.contains("User=") && !content.contains("DynamicUser="))
                {
                    score += 0.5;
                }

                score = score.clamp(0.0, 10.0);

                let predicate = if score <= 2.0 {
                    "OK"
                } else if score <= 5.0 {
                    "MEDIUM"
                } else if score <= 7.5 {
                    "EXPOSED"
                } else {
                    "UNSAFE"
                };

                let happy = if score <= 2.0 {
                    "😀"
                } else if score <= 5.0 {
                    "😐"
                } else if score <= 7.5 {
                    "🙁"
                } else {
                    "😨"
                };

                println!("{:<40} {:>4.1} {:<10} {}", unit, score, predicate, happy);
            }
            None => {
                println!("{unit}: unit file not found");
            }
        }
    }
}

fn find_unit_file(name: &str) -> Option<PathBuf> {
    for dir in system_unit_paths() {
        let path = dir.join(name);
        if path.exists() {
            return Some(path);
        }
    }
    None
}

// ── Plot (SVG) ────────────────────────────────────────────────────────────

/// Color for a unit bar based on the unit type suffix.
fn unit_color(name: &str) -> &'static str {
    if name.ends_with(".target") {
        "#4e9a06" // green
    } else if name.ends_with(".service") {
        "#729fcf" // blue
    } else if name.ends_with(".socket") {
        "#ef2929" // red
    } else if name.ends_with(".mount") || name.ends_with(".automount") {
        "#ad7fa8" // purple
    } else if name.ends_with(".timer") {
        "#fcaf3e" // orange
    } else if name.ends_with(".device") {
        "#e9b96e" // tan
    } else if name.ends_with(".path") {
        "#fce94f" // yellow
    } else if name.ends_with(".slice") || name.ends_with(".scope") {
        "#8ae234" // light green
    } else {
        "#888a85" // grey
    }
}

fn cmd_plot() {
    let bt = read_boot_timing();
    let mut timings = read_unit_timings();

    if timings.is_empty() {
        eprintln!("No unit timing data available in /run/rust-systemd/timing/.");
        eprintln!("Boot the system with rust-systemd to generate timing data.");
        process::exit(1);
    }

    // Sort by activation start time
    timings.sort_by_key(|t| t.activating_us);

    let total_us = bt
        .total_us
        .or_else(|| timings.iter().map(|t| t.active_us).max())
        .unwrap_or(1);

    // SVG dimensions
    let left_margin = 300.0_f64;
    let right_margin = 50.0;
    let top_margin = 120.0;
    let row_height = 18.0;
    let bar_height = 14.0;
    let chart_width = 800.0_f64;
    let total_width = left_margin + chart_width + right_margin;
    let total_height = top_margin + (timings.len() as f64 * row_height) + 60.0;

    let scale = chart_width / total_us as f64;

    println!(r#"<?xml version="1.0" encoding="UTF-8" standalone="no"?>"#);
    println!(
        r#"<svg xmlns="http://www.w3.org/2000/svg" width="{total_width}" height="{total_height}" version="1.1">"#
    );
    println!(r#"<defs><style type="text/css">"#);
    println!(
        r#"  text {{ font-family: "Liberation Sans", sans-serif; font-size: 10px; fill: #000; }}"#
    );
    println!(r#"  text.left {{ text-anchor: end; }}"#);
    println!(r#"  text.header {{ font-size: 14px; font-weight: bold; }}"#);
    println!(r#"  text.phase {{ font-size: 11px; }}"#);
    println!(r#"  rect.bg {{ fill: #fff; }}"#);
    println!(r#"  line.grid {{ stroke: #ddd; stroke-width: 0.5; }}"#);
    println!(r#"</style></defs>"#);

    // Background
    println!(r#"<rect class="bg" x="0" y="0" width="{total_width}" height="{total_height}"/>"#);

    // Title
    let host = hostname().unwrap_or_else(|| "unknown".to_string());
    println!(
        r#"<text class="header" x="{}" y="20">Boot chart for {host}</text>"#,
        total_width / 2.0
    );

    // Phase summary bar
    let phase_y = 40.0;
    let mut phase_x = left_margin;

    if let Some(k) = bt.kernel_us {
        let w = k as f64 * scale;
        let color = "#fee391";
        println!(r#"<rect x="{phase_x}" y="{phase_y}" width="{w}" height="20" fill="{color}"/>"#);
        println!(
            r#"<text class="phase" x="{}" y="{}">kernel ({})</text>"#,
            phase_x + w / 2.0,
            phase_y + 14.0,
            format_usec(k)
        );
        phase_x += w;
    }
    if let Some(i) = bt.initrd_us {
        let w = i as f64 * scale;
        let color = "#fdd0a2";
        println!(r#"<rect x="{phase_x}" y="{phase_y}" width="{w}" height="20" fill="{color}"/>"#);
        println!(
            r#"<text class="phase" x="{}" y="{}">initrd ({})</text>"#,
            phase_x + w / 2.0,
            phase_y + 14.0,
            format_usec(i)
        );
        phase_x += w;
    }
    if let Some(u) = bt.userspace_us {
        let w = u as f64 * scale;
        let color = "#c6dbef";
        println!(r#"<rect x="{phase_x}" y="{phase_y}" width="{w}" height="20" fill="{color}"/>"#);
        println!(
            r#"<text class="phase" x="{}" y="{}">userspace ({})</text>"#,
            phase_x + w / 2.0,
            phase_y + 14.0,
            format_usec(u)
        );
    }

    // Time axis
    let axis_y = top_margin - 15.0;
    let tick_count = 10usize;
    for i in 0..=tick_count {
        let frac = i as f64 / tick_count as f64;
        let x = left_margin + frac * chart_width;
        let t = (frac * total_us as f64) as u64;
        println!(r#"<line class="grid" x1="{x}" y1="{axis_y}" x2="{x}" y2="{total_height}"/>"#);
        println!(
            r#"<text x="{x}" y="{}" style="text-anchor:middle;font-size:9px">{}</text>"#,
            axis_y - 2.0,
            format_usec(t)
        );
    }

    // Unit bars
    for (i, t) in timings.iter().enumerate() {
        let y = top_margin + i as f64 * row_height;
        let x_start = left_margin + t.activating_us as f64 * scale;
        let activating_w = (t.active_us.saturating_sub(t.activating_us)) as f64 * scale;
        let bar_w = activating_w.max(1.0);
        let color = unit_color(&t.name);

        // Activating phase (lighter)
        println!(
            r#"<rect x="{x_start}" y="{}" width="{bar_w}" height="{bar_height}" fill="{color}" opacity="0.5"/>"#,
            y + (row_height - bar_height) / 2.0
        );
        // Active marker (full color, right edge)
        let active_x = left_margin + t.active_us as f64 * scale;
        println!(
            r#"<rect x="{}" y="{}" width="2" height="{bar_height}" fill="{color}"/>"#,
            active_x - 1.0,
            y + (row_height - bar_height) / 2.0
        );

        // Unit name label
        let label_text = if t.name.len() > 38 {
            format!("{}...", &t.name[..35])
        } else {
            t.name.clone()
        };
        println!(
            r#"<text class="left" x="{}" y="{}">{label_text} ({})</text>"#,
            left_margin - 5.0,
            y + row_height / 2.0 + 3.0,
            format_usec(t.duration_us())
        );
    }

    // Legend
    let legend_y = total_height - 40.0;
    let legend_items: &[(&str, &str)] = &[
        ("Service", "#729fcf"),
        ("Target", "#4e9a06"),
        ("Socket", "#ef2929"),
        ("Mount", "#ad7fa8"),
        ("Timer", "#fcaf3e"),
        ("Device", "#e9b96e"),
        ("Other", "#888a85"),
    ];
    let mut lx = left_margin;
    for &(label, color) in legend_items {
        println!(r#"<rect x="{lx}" y="{legend_y}" width="12" height="12" fill="{color}"/>"#);
        println!(
            r#"<text x="{}" y="{}">{label}</text>"#,
            lx + 16.0,
            legend_y + 10.0
        );
        lx += 80.0;
    }

    println!("</svg>");
}

// ── ELF inspection ────────────────────────────────────────────────────────

/// Read a u16 from a byte slice at the given offset with the given endianness.
fn elf_read_u16(data: &[u8], offset: usize, little_endian: bool) -> u16 {
    if little_endian {
        u16::from_le_bytes([data[offset], data[offset + 1]])
    } else {
        u16::from_be_bytes([data[offset], data[offset + 1]])
    }
}

/// Read a u32 from a byte slice at the given offset with the given endianness.
fn elf_read_u32(data: &[u8], offset: usize, little_endian: bool) -> u32 {
    let b = &data[offset..offset + 4];
    if little_endian {
        u32::from_le_bytes([b[0], b[1], b[2], b[3]])
    } else {
        u32::from_be_bytes([b[0], b[1], b[2], b[3]])
    }
}

/// Read a u64 from a byte slice at the given offset with the given endianness.
fn elf_read_u64(data: &[u8], offset: usize, little_endian: bool) -> u64 {
    let b = &data[offset..offset + 8];
    if little_endian {
        u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]])
    } else {
        u64::from_be_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]])
    }
}

/// ELF machine type name.
fn elf_machine_name(em: u16) -> &'static str {
    match em {
        0x03 => "x86",
        0x08 => "MIPS",
        0x14 => "PowerPC",
        0x15 => "PowerPC64",
        0x28 => "ARM",
        0x3E => "x86-64",
        0xB7 => "AArch64",
        0xF3 => "RISC-V",
        0xF7 => "BPF",
        _ => "unknown",
    }
}

/// ELF OS/ABI name.
fn elf_osabi_name(osabi: u8) -> &'static str {
    match osabi {
        0 => "UNIX System V",
        1 => "HP-UX",
        2 => "NetBSD",
        3 => "GNU/Linux",
        6 => "Solaris",
        9 => "FreeBSD",
        12 => "OpenBSD",
        _ => "unknown",
    }
}

/// ELF type name.
fn elf_type_name(et: u16) -> &'static str {
    match et {
        0 => "NONE",
        1 => "REL (Relocatable)",
        2 => "EXEC (Executable)",
        3 => "DYN (Shared object)",
        4 => "CORE (Core dump)",
        _ => "unknown",
    }
}

/// Inspect a single ELF file and print metadata.
fn inspect_elf_file(path: &str) -> Result<(), String> {
    let mut file = fs::File::open(path).map_err(|e| format!("Cannot open {path}: {e}"))?;
    let mut data = Vec::new();
    file.read_to_end(&mut data)
        .map_err(|e| format!("Cannot read {path}: {e}"))?;

    // Check ELF magic
    if data.len() < 64 || &data[0..4] != b"\x7fELF" {
        return Err(format!("{path}: Not an ELF file"));
    }

    let class = data[4]; // 1 = 32-bit, 2 = 64-bit
    let is_64 = class == 2;
    let little_endian = data[5] == 1;
    let osabi = data[7];
    let elf_type = elf_read_u16(&data, 16, little_endian);
    let machine = elf_read_u16(&data, 18, little_endian);

    println!("           {path}:");
    println!("      Type: {}", elf_type_name(elf_type));
    println!("     Class: {}", if is_64 { "ELF64" } else { "ELF32" });
    println!(
        "      Data: {} endian",
        if little_endian { "little" } else { "big" }
    );
    println!("    OS/ABI: {}", elf_osabi_name(osabi));
    println!("   Machine: {}", elf_machine_name(machine));

    // Parse section headers to find interesting sections
    let (sh_offset, sh_entsize, sh_num, sh_strndx) = if is_64 {
        let sh_off = elf_read_u64(&data, 40, little_endian) as usize;
        let sh_ent = elf_read_u16(&data, 58, little_endian) as usize;
        let sh_n = elf_read_u16(&data, 60, little_endian) as usize;
        let sh_str = elf_read_u16(&data, 62, little_endian) as usize;
        (sh_off, sh_ent, sh_n, sh_str)
    } else {
        let sh_off = elf_read_u32(&data, 32, little_endian) as usize;
        let sh_ent = elf_read_u16(&data, 46, little_endian) as usize;
        let sh_n = elf_read_u16(&data, 48, little_endian) as usize;
        let sh_str = elf_read_u16(&data, 50, little_endian) as usize;
        (sh_off, sh_ent, sh_n, sh_str)
    };

    if sh_offset == 0 || sh_num == 0 || sh_entsize == 0 {
        println!("  (no section headers)");
        return Ok(());
    }

    // Read section name string table
    let strtab_offset = if sh_strndx < sh_num {
        let entry = sh_offset + sh_strndx * sh_entsize;
        if is_64 {
            elf_read_u64(&data, entry + 24, little_endian) as usize
        } else {
            elf_read_u32(&data, entry + 16, little_endian) as usize
        }
    } else {
        0
    };

    let get_section_name = |name_offset: usize| -> String {
        if strtab_offset == 0 || strtab_offset + name_offset >= data.len() {
            return String::new();
        }
        let start = strtab_offset + name_offset;
        let end = data[start..]
            .iter()
            .position(|&b| b == 0)
            .map(|p| start + p)
            .unwrap_or(data.len());
        String::from_utf8_lossy(&data[start..end]).to_string()
    };

    // Build-ID from .note.gnu.build-id
    let mut build_id: Option<String> = None;
    let mut package_note: Option<String> = None;

    for i in 0..sh_num {
        let entry = sh_offset + i * sh_entsize;
        if entry + sh_entsize > data.len() {
            break;
        }

        let name_idx = elf_read_u32(&data, entry, little_endian) as usize;
        let sh_type = elf_read_u32(&data, entry + 4, little_endian);
        let (sec_offset, sec_size) = if is_64 {
            (
                elf_read_u64(&data, entry + 24, little_endian) as usize,
                elf_read_u64(&data, entry + 32, little_endian) as usize,
            )
        } else {
            (
                elf_read_u32(&data, entry + 16, little_endian) as usize,
                elf_read_u32(&data, entry + 20, little_endian) as usize,
            )
        };

        let sec_name = get_section_name(name_idx);

        // SHT_NOTE = 7
        if sh_type == 7 && sec_offset + sec_size <= data.len() {
            let note_data = &data[sec_offset..sec_offset + sec_size];
            let mut off = 0;
            while off + 12 <= note_data.len() {
                let namesz = elf_read_u32(note_data, off, little_endian) as usize;
                let descsz = elf_read_u32(note_data, off + 4, little_endian) as usize;
                let note_type = elf_read_u32(note_data, off + 8, little_endian);
                let name_start = off + 12;
                let name_end = name_start + namesz;
                let align4 = |x: usize| (x + 3) & !3;
                let desc_start = align4(name_end);
                let desc_end = desc_start + descsz;

                if desc_end > note_data.len() {
                    break;
                }

                let note_name = if namesz > 0 && name_end <= note_data.len() {
                    let end = if note_data[name_end - 1] == 0 {
                        name_end - 1
                    } else {
                        name_end
                    };
                    String::from_utf8_lossy(&note_data[name_start..end]).to_string()
                } else {
                    String::new()
                };

                // NT_GNU_BUILD_ID = 3, owner "GNU"
                if note_name == "GNU" && note_type == 3 && build_id.is_none() {
                    let id_bytes = &note_data[desc_start..desc_end];
                    build_id = Some(
                        id_bytes
                            .iter()
                            .map(|b| format!("{b:02x}"))
                            .collect::<String>(),
                    );
                }

                // .note.package (FDO package metadata), owner "FDO"
                if (note_name == "FDO" || sec_name == ".note.package") && note_type == 0xcafe1a7e {
                    let json_bytes = &note_data[desc_start..desc_end];
                    // Trim trailing NULs
                    let json_str = String::from_utf8_lossy(json_bytes);
                    let trimmed = json_str.trim_end_matches('\0').trim();
                    if !trimmed.is_empty() {
                        package_note = Some(trimmed.to_string());
                    }
                }

                off = align4(desc_end);
            }
        }
    }

    if let Some(ref id) = build_id {
        println!("  Build ID: {id}");
    }
    if let Some(ref pkg) = package_note {
        println!("   Package: {pkg}");
    }

    // Show interpreter (.interp section)
    for i in 0..sh_num {
        let entry = sh_offset + i * sh_entsize;
        if entry + sh_entsize > data.len() {
            break;
        }
        let name_idx = elf_read_u32(&data, entry, little_endian) as usize;
        let sec_name = get_section_name(name_idx);
        if sec_name == ".interp" {
            let (sec_offset, sec_size) = if is_64 {
                (
                    elf_read_u64(&data, entry + 24, little_endian) as usize,
                    elf_read_u64(&data, entry + 32, little_endian) as usize,
                )
            } else {
                (
                    elf_read_u32(&data, entry + 16, little_endian) as usize,
                    elf_read_u32(&data, entry + 20, little_endian) as usize,
                )
            };
            if sec_offset + sec_size <= data.len() {
                let interp = String::from_utf8_lossy(&data[sec_offset..sec_offset + sec_size]);
                let trimmed = interp.trim_end_matches('\0');
                println!("   Interp.: {trimmed}");
            }
            break;
        }
    }

    if build_id.is_none() && package_note.is_none() {
        println!("  (no embedded package metadata found)");
    }

    Ok(())
}

fn cmd_inspect_elf(files: &[String]) {
    if files.is_empty() {
        eprintln!("No ELF binary specified.");
        process::exit(1);
    }

    let mut any_error = false;
    for file in files {
        if let Err(e) = inspect_elf_file(file) {
            eprintln!("{e}");
            any_error = true;
        }
        if files.len() > 1 {
            println!();
        }
    }

    if any_error {
        process::exit(1);
    }
}

// ── FD store ──────────────────────────────────────────────────────────────

fn cmd_fdstore(unit: &str, json: Option<&str>) {
    // Query PID 1's live fd store over the control socket. The manager returns a
    // JSON array of per-fd metadata (fdname, type, devno, inode, rdevno, path,
    // flags), mirroring systemd's DumpFileDescriptorStore. Exit 1 when the store
    // is empty/absent, which the tests (and upstream) rely on.
    let socket_path = "/run/systemd/rust-systemd-notify/control.socket";
    let request =
        format!(r#"{{"jsonrpc":"2.0","method":"fdstore-dump","params":"{unit}","id":1}}"#);
    let entries: Vec<serde_json::Value> = {
        use std::io::Write;
        let mut got = None;
        if let Ok(mut stream) = std::os::unix::net::UnixStream::connect(socket_path) {
            let _ = stream.write_all(request.as_bytes());
            let _ = stream.shutdown(std::net::Shutdown::Write);
            if let Ok(resp) = serde_json::from_reader::<_, serde_json::Value>(&mut stream) {
                if resp.get("error").is_some() {
                    eprintln!("No file descriptor store data found for {unit}.");
                    std::process::exit(1);
                }
                if let Some(serde_json::Value::Array(arr)) = resp.get("result") {
                    got = Some(arr.clone());
                }
            }
        }
        match got {
            Some(v) => v,
            None => {
                eprintln!("No file descriptor store data found for {unit}.");
                std::process::exit(1);
            }
        }
    };

    if entries.is_empty() {
        eprintln!("No file descriptor store entries for {unit}.");
        std::process::exit(1);
    }

    if let Some(mode) = json {
        // Emit fields in the order upstream's DumpFileDescriptorStore uses
        // (fdname, type, devno, inode, rdevno, path, flags); serde_json would
        // otherwise sort keys alphabetically, which the TEST-80 grep rejects.
        let field =
            |e: &serde_json::Value, k: &str| e.get(k).cloned().unwrap_or(serde_json::Value::Null);
        let objs: Vec<String> = entries
            .iter()
            .map(|e| {
                format!(
                    r#"{{"fdname":{},"type":{},"devno":{},"inode":{},"rdevno":{},"path":{},"flags":{}}}"#,
                    field(e, "fdname"),
                    field(e, "type"),
                    field(e, "devno"),
                    field(e, "inode"),
                    field(e, "rdevno"),
                    field(e, "path"),
                    field(e, "flags"),
                )
            })
            .collect();
        if mode == "pretty" {
            println!("[\n\t{}\n]", objs.join(",\n\t"));
        } else {
            println!("[{}]", objs.join(","));
        }
    } else {
        // Text: a header line plus one line per entry, so `wc -l` == 1 + N
        // (upstream prints 2 lines for a single stored fd).
        println!("File Descriptor Store of {unit}:");
        for e in &entries {
            let s = |k: &str| e.get(k).and_then(|v| v.as_str()).unwrap_or("-").to_string();
            println!("  {}  {}  {}", s("fdname"), s("path"), s("flags"));
        }
    }
}

// ── Image policy ──────────────────────────────────────────────────────────

/// Known partition designations for image policies.
const IMAGE_POLICY_PARTITIONS: &[&str] = &[
    "root",
    "usr",
    "home",
    "srv",
    "esp",
    "xbootldr",
    "swap",
    "root-verity",
    "root-verity-sig",
    "usr-verity",
    "usr-verity-sig",
    "tmp",
    "var",
];

/// Known use policies for partitions.
const IMAGE_POLICY_USES: &[&str] = &[
    "verity",
    "signed",
    "encrypted",
    "unprotected",
    "unused",
    "absent",
    "ignore",
];

/// Parse a single partition policy element like "root=verity+signed+encrypted".
fn parse_partition_policy(element: &str) -> Result<(String, Vec<String>), String> {
    let (partition, uses_str) = element
        .split_once('=')
        .ok_or_else(|| format!("Invalid policy element (missing '='): {element}"))?;

    let partition = partition.trim().to_lowercase();
    if partition != "*" && !IMAGE_POLICY_PARTITIONS.contains(&partition.as_str()) {
        return Err(format!("Unknown partition designation: {partition}"));
    }

    let uses: Vec<String> = uses_str
        .split('+')
        .map(|s| s.trim().to_lowercase())
        .collect();

    for u in &uses {
        if !IMAGE_POLICY_USES.contains(&u.as_str()) {
            return Err(format!(
                "Unknown use policy '{u}' for partition '{partition}'"
            ));
        }
    }

    Ok((partition, uses))
}

/// Normalize an image policy string.
fn normalize_image_policy(policy: &str) -> Result<String, String> {
    let policy = policy.trim();
    if policy.is_empty() {
        return Err("Empty image policy".to_string());
    }

    // Special well-known policies
    match policy {
        "allow" | "*" => return Ok("*=verity+signed+encrypted+unprotected+unused".to_string()),
        "deny" => return Ok("*=absent".to_string()),
        "ignore" => return Ok("*=ignore".to_string()),
        _ => {}
    }

    let elements: Vec<&str> = policy.split(':').collect();
    let mut parts = Vec::new();

    for element in &elements {
        let (partition, uses) = parse_partition_policy(element)?;
        parts.push(format!("{}={}", partition, uses.join("+")));
    }

    Ok(parts.join(":"))
}

fn cmd_image_policy(policies: &[String]) {
    if policies.is_empty() {
        eprintln!("No image policy specified.");
        eprintln!();
        eprintln!("Usage: systemd-analyze image-policy POLICY...");
        eprintln!();
        eprintln!(
            "Partition designations: {}",
            IMAGE_POLICY_PARTITIONS.join(", ")
        );
        eprintln!("Use policies: {}", IMAGE_POLICY_USES.join(", "));
        eprintln!();
        eprintln!("Special policies: allow, deny, ignore");
        eprintln!(
            "Example: root=verity+signed+encrypted+unprotected:swap=absent:home=encrypted+unprotected"
        );
        process::exit(1);
    }

    let mut any_error = false;
    for policy in policies {
        match normalize_image_policy(policy) {
            Ok(normalized) => {
                println!("  Original: {policy}");
                println!("Normalized: {normalized}");

                // Decompose and display
                for element in normalized.split(':') {
                    if let Some((part, uses)) = element.split_once('=') {
                        let uses_list: Vec<&str> = uses.split('+').collect();
                        println!("  {part:>20} -> {}", uses_list.join(", "));
                    }
                }
                println!();
            }
            Err(e) => {
                eprintln!("Invalid policy '{policy}': {e}");
                any_error = true;
            }
        }
    }

    if any_error {
        process::exit(1);
    }
}

// ── TPM2 PCRs ─────────────────────────────────────────────────────────────

/// PCR register descriptions.
fn pcr_description(index: u32) -> &'static str {
    match index {
        0 => "SRTM Contents (platform firmware)",
        1 => "Platform Configuration",
        2 => "Option ROM Code",
        3 => "Option ROM Configuration and Data",
        4 => "IPL Code (boot loader code)",
        5 => "IPL Configuration and Data (boot loader config)",
        6 => "State Transition and Wake Events",
        7 => "Secure Boot Policy",
        8 => "Kernel command line (grub, sd-stub)",
        9 => "Kernel image/initrd (grub, sd-stub)",
        10 => "Reserved for IMA",
        11 => "Unified Kernel Image components (sd-stub)",
        12 => "Kernel command line overrides (sd-stub)",
        13 => "System Extensions (sd-stub)",
        14 => "MOK certificates and hashes (shim)",
        15 => "TSS/User defined",
        16..=23 => "Dynamic/User defined",
        _ => "Unknown",
    }
}

fn cmd_pcrs() {
    // Try multiple TPM sysfs paths
    let hash_algs = ["sha256", "sha1", "sha384", "sha512"];
    let mut found = false;

    for alg in &hash_algs {
        let pcr_dir = format!("/sys/class/tpm/tpm0/pcr-{alg}");
        let path = Path::new(&pcr_dir);

        if !path.is_dir() {
            continue;
        }

        if !found {
            println!("TPM2 PCR Values:");
            println!();
        }
        found = true;
        println!("  Algorithm: {alg}");
        println!("  {:>3}  {:<48}  DESCRIPTION", "NR", "VALUE");

        // Read PCR 0-23
        for i in 0..24u32 {
            let pcr_file = format!("{pcr_dir}/{i}");
            let value =
                fs::read_to_string(&pcr_file).unwrap_or_else(|_| "(unreadable)".to_string());
            let value = value.trim();
            let desc = pcr_description(i);
            println!("  {:>3}  {:<48}  {desc}", i, value);
        }
        println!();
    }

    if !found {
        // No sysfs PCR data; try /dev/tpm0 existence
        if Path::new("/dev/tpm0").exists() || Path::new("/dev/tpmrm0").exists() {
            println!("TPM2 device found but PCR sysfs interface not available.");
            println!("PCR values could not be read from /sys/class/tpm/tpm0/pcr-*/");
        } else {
            println!("No TPM2 device found.");
            println!("Looked for /sys/class/tpm/tpm0/pcr-sha256/ and /dev/tpm0.");
        }
        process::exit(1);
    }
}

// ── TPM2 SRK ──────────────────────────────────────────────────────────────

fn cmd_srk() {
    // The SRK (Storage Root Key) is a primary key in the TPM2 storage hierarchy.
    // We check for its existence and display available information.

    println!("TPM2 SRK (Storage Root Key):");
    println!();

    // Check TPM device availability
    let has_tpm = Path::new("/dev/tpmrm0").exists() || Path::new("/dev/tpm0").exists();

    if !has_tpm {
        println!("No TPM2 device found.");
        println!("Looked for /dev/tpmrm0 and /dev/tpm0.");
        process::exit(1);
    }

    // Show TPM device info
    if Path::new("/dev/tpmrm0").exists() {
        println!("  Device: /dev/tpmrm0 (resource manager)");
    } else {
        println!("  Device: /dev/tpm0 (direct access)");
    }

    // Read TPM version info
    if let Ok(caps) = fs::read_to_string("/sys/class/tpm/tpm0/caps") {
        for line in caps.lines() {
            let line = line.trim();
            if !line.is_empty() {
                println!("  {line}");
            }
        }
    }

    // Read TPM device description
    if let Ok(desc) = fs::read_to_string("/sys/class/tpm/tpm0/description") {
        let desc = desc.trim();
        if !desc.is_empty() {
            println!("  Description: {desc}");
        }
    }

    // Read TPM PCR banks to show which algorithms are supported
    let hash_algs = ["sha256", "sha384", "sha512", "sha1"];
    let mut supported_algs = Vec::new();
    for alg in &hash_algs {
        let pcr_dir = format!("/sys/class/tpm/tpm0/pcr-{alg}");
        if Path::new(&pcr_dir).is_dir() {
            supported_algs.push(*alg);
        }
    }

    if !supported_algs.is_empty() {
        println!("  Supported hash algorithms: {}", supported_algs.join(", "));
    }

    // Check tpm2-tools availability
    if let Ok(output) = std::process::Command::new("tpm2_readpublic")
        .args(["-c", "0x81000001"])
        .output()
        && output.status.success()
    {
        println!();
        println!("  SRK public key (handle 0x81000001):");
        let stdout = String::from_utf8_lossy(&output.stdout);
        for line in stdout.lines() {
            println!("    {line}");
        }
        return;
    }

    // Also try the well-known SRK at the owner hierarchy primary
    if let Ok(output) = std::process::Command::new("tpm2_createprimary")
        .args([
            "-C",
            "o",
            "-G",
            "rsa2048",
            "-c",
            "/dev/null",
            "--format=pem",
            "-Q",
        ])
        .stderr(std::process::Stdio::null())
        .output()
        && output.status.success()
    {
        println!();
        println!("  SRK can be created in owner hierarchy (RSA-2048).");
    }

    println!();
    println!("  Note: Full SRK display requires tpm2-tools (tpm2_readpublic, tpm2_createprimary).");
    println!("  The SRK is a primary key in the TPM2 owner hierarchy used for sealing");
    println!("  secrets and key wrapping. Its handle is typically 0x81000001.");
}

// ── Exit status table ─────────────────────────────────────────────────────

/// All known exit statuses, matching C systemd's table exactly.
const EXIT_STATUS_TABLE: &[(&str, u8, &str)] = &[
    ("SUCCESS", 0, "libc"),
    ("FAILURE", 1, "libc"),
    ("INVALIDARGUMENT", 2, "LSB"),
    ("NOTIMPLEMENTED", 3, "LSB"),
    ("NOPERMISSION", 4, "LSB"),
    ("NOTINSTALLED", 5, "LSB"),
    ("NOTCONFIGURED", 6, "LSB"),
    ("NOTRUNNING", 7, "LSB"),
    ("USAGE", 64, "BSD"),
    ("DATAERR", 65, "BSD"),
    ("NOINPUT", 66, "BSD"),
    ("NOUSER", 67, "BSD"),
    ("NOHOST", 68, "BSD"),
    ("UNAVAILABLE", 69, "BSD"),
    ("SOFTWARE", 70, "BSD"),
    ("OSERR", 71, "BSD"),
    ("OSFILE", 72, "BSD"),
    ("CANTCREAT", 73, "BSD"),
    ("IOERR", 74, "BSD"),
    ("TEMPFAIL", 75, "BSD"),
    ("PROTOCOL", 76, "BSD"),
    ("NOPERM", 77, "BSD"),
    ("CONFIG", 78, "BSD"),
    ("CHDIR", 200, "systemd"),
    ("NICE", 201, "systemd"),
    ("FDS", 202, "systemd"),
    ("EXEC", 203, "systemd"),
    ("MEMORY", 204, "systemd"),
    ("LIMITS", 205, "systemd"),
    ("OOM_ADJUST", 206, "systemd"),
    ("SIGNAL_MASK", 207, "systemd"),
    ("STDIN", 208, "systemd"),
    ("STDOUT", 209, "systemd"),
    ("CHROOT", 210, "systemd"),
    ("IOPRIO", 211, "systemd"),
    ("TIMERSLACK", 212, "systemd"),
    ("SECUREBITS", 213, "systemd"),
    ("SETSCHEDULER", 214, "systemd"),
    ("CPUAFFINITY", 215, "systemd"),
    ("GROUP", 216, "systemd"),
    ("USER", 217, "systemd"),
    ("CAPABILITIES", 218, "systemd"),
    ("CGROUP", 219, "systemd"),
    ("SETSID", 220, "systemd"),
    ("CONFIRM", 221, "systemd"),
    ("STDERR", 222, "systemd"),
    ("PAM", 224, "systemd"),
    ("NETWORK", 225, "systemd"),
    ("NAMESPACE", 226, "systemd"),
    ("NO_NEW_PRIVILEGES", 227, "systemd"),
    ("SECCOMP", 228, "systemd"),
    ("SELINUX_CONTEXT", 229, "systemd"),
    ("PERSONALITY", 230, "systemd"),
    ("APPARMOR", 231, "systemd"),
    ("ADDRESS_FAMILIES", 232, "systemd"),
    ("RUNTIME_DIRECTORY", 233, "systemd"),
    ("CHOWN", 235, "systemd"),
    ("SMACK_PROCESS_LABEL", 236, "systemd"),
    ("KEYRING", 237, "systemd"),
    ("STATE_DIRECTORY", 238, "systemd"),
    ("CACHE_DIRECTORY", 239, "systemd"),
    ("LOGS_DIRECTORY", 240, "systemd"),
    ("CONFIGURATION_DIRECTORY", 241, "systemd"),
    ("NUMA_POLICY", 242, "systemd"),
    ("CREDENTIALS", 243, "systemd"),
    ("BPF", 244, "systemd"),
    ("KSM", 245, "systemd"),
    ("MEMORY_THP", 246, "systemd"),
    ("EXCEPTION", 255, "systemd"),
];

fn cmd_exit_status(statuses: &[String]) {
    // Resolve every argument first. C's verb_exit_status errors out, printing no
    // table, on the first invalid status, and prints rows in argument order (it
    // does not sort). A name is matched case-sensitively (exit_status_from_string
    // uses streq); otherwise the argument must be a u8 (0..=255), which shows as
    // "-"/"-" when no named mapping exists. Anything else is "Invalid exit
    // status".
    let rows: Vec<(&str, u8, &str)> = if statuses.is_empty() {
        EXIT_STATUS_TABLE.to_vec()
    } else {
        let mut rows = Vec::with_capacity(statuses.len());
        for s in statuses {
            let resolved = EXIT_STATUS_TABLE
                .iter()
                .find(|&&(n, _, _)| n == s.as_str())
                .copied()
                .or_else(|| {
                    s.parse::<u8>().ok().map(|num| {
                        EXIT_STATUS_TABLE
                            .iter()
                            .find(|&&(_, c, _)| c == num)
                            .copied()
                            .unwrap_or(("-", num, "-"))
                    })
                });
            match resolved {
                Some(row) => rows.push(row),
                None => {
                    eprintln!("Invalid exit status \"{s}\".");
                    std::process::exit(1);
                }
            }
        }
        rows
    };

    // Column widths follow C's table formatter: NAME fits the widest name shown
    // (never narrower than its header), STATUS is right-aligned and at least as
    // wide as "STATUS", and CLASS is the trailing column.
    let name_w = rows
        .iter()
        .map(|&(n, _, _)| n.len())
        .max()
        .unwrap_or(0)
        .max("NAME".len());
    let status_w = rows
        .iter()
        .map(|&(_, c, _)| c.to_string().len())
        .max()
        .unwrap_or(0)
        .max("STATUS".len());
    println!("{:<name_w$} {:>status_w$} CLASS", "NAME", "STATUS");
    for (name, code, class) in rows {
        println!("{:<name_w$} {:>status_w$} {}", name, code, class);
    }
}

// ── Capability table ──────────────────────────────────────────────────────

/// Linux capabilities, ordered by number (matches /usr/include/linux/capability.h).
const CAPABILITY_TABLE: &[(&str, u32)] = &[
    ("cap_chown", 0),
    ("cap_dac_override", 1),
    ("cap_dac_read_search", 2),
    ("cap_fowner", 3),
    ("cap_fsetid", 4),
    ("cap_kill", 5),
    ("cap_setgid", 6),
    ("cap_setuid", 7),
    ("cap_setpcap", 8),
    ("cap_linux_immutable", 9),
    ("cap_net_bind_service", 10),
    ("cap_net_broadcast", 11),
    ("cap_net_admin", 12),
    ("cap_net_raw", 13),
    ("cap_ipc_lock", 14),
    ("cap_ipc_owner", 15),
    ("cap_sys_module", 16),
    ("cap_sys_rawio", 17),
    ("cap_sys_chroot", 18),
    ("cap_sys_ptrace", 19),
    ("cap_sys_pacct", 20),
    ("cap_sys_admin", 21),
    ("cap_sys_boot", 22),
    ("cap_sys_nice", 23),
    ("cap_sys_resource", 24),
    ("cap_sys_time", 25),
    ("cap_sys_tty_config", 26),
    ("cap_mknod", 27),
    ("cap_lease", 28),
    ("cap_audit_write", 29),
    ("cap_audit_control", 30),
    ("cap_setfcap", 31),
    ("cap_mac_override", 32),
    ("cap_mac_admin", 33),
    ("cap_syslog", 34),
    ("cap_wake_alarm", 35),
    ("cap_block_suspend", 36),
    ("cap_audit_read", 37),
    ("cap_perfmon", 38),
    ("cap_bpf", 39),
    ("cap_checkpoint_restore", 40),
];

fn cmd_capability(capabilities: &[String], mask: bool) {
    // The highest capability number rust knows. C uses MAX(CAP_LAST_CAP,
    // cap_last_cap()) which also probes the running kernel, so on a newer kernel
    // C may accept a higher number than rust does.
    let last_cap = CAPABILITY_TABLE.iter().map(|&(_, n)| n).max().unwrap_or(0);

    // Resolve the rows to print. C's verb_capabilities resolves every argument
    // first and bails out with an error, printing no table at all, on the first
    // unknown capability; every mode emits the table sorted by number (the full
    // table is naturally ordered, the others via table_set_sort).
    let rows: Vec<(&str, u32)> = if mask {
        // Mask mode: `-m`/`--mask` is a flag; the single positional argument is a
        // hex capability mask and each set bit selects that capability.
        if capabilities.len() != 1 {
            eprintln!("Exactly 1 positional argument expected.");
            std::process::exit(1);
        }
        let arg = &capabilities[0];
        let hex = arg.strip_prefix("0x").unwrap_or(arg);
        let Ok(mut cap_mask) = u64::from_str_radix(hex, 16) else {
            eprintln!("Capability mask \"{arg}\" is not valid.");
            std::process::exit(1);
        };
        let mut rows = Vec::new();
        let mut c: u32 = 0;
        while cap_mask != 0 {
            if cap_mask & 1 != 0 {
                if c > last_cap {
                    eprintln!("Capability {c} is not known.");
                    std::process::exit(1);
                }
                if let Some(&row) = CAPABILITY_TABLE.iter().find(|&&(_, n)| n == c) {
                    rows.push(row);
                }
            }
            c += 1;
            cap_mask >>= 1;
        }
        rows.sort_by_key(|&(_, n)| n);
        rows
    } else if capabilities.is_empty() {
        CAPABILITY_TABLE.to_vec()
    } else {
        let mut rows = Vec::with_capacity(capabilities.len());
        for s in capabilities {
            let found = if let Ok(num) = s.parse::<u32>() {
                CAPABILITY_TABLE.iter().find(|&&(_, n)| n == num).copied()
            } else {
                // C's capability_from_name matches the full "cap_xxx" name
                // case-insensitively; it does not accept a bare name without the
                // "cap_" prefix (e.g. "sys_admin" is unknown).
                let lower = s.to_lowercase();
                CAPABILITY_TABLE.iter().find(|&&(n, _)| n == lower).copied()
            };
            match found {
                Some(row) => rows.push(row),
                None => {
                    // Match C's message and its print-nothing-on-error behavior.
                    eprintln!("Capability \"{s}\" is not known.");
                    std::process::exit(1);
                }
            }
        }
        rows.sort_by_key(|&(_, n)| n);
        rows
    };

    // Column widths follow C's table formatter: NAME fits the widest name shown
    // (never narrower than the "NAME" header), NUMBER stays right-aligned and at
    // least as wide as its header.
    let name_w = rows
        .iter()
        .map(|&(n, _)| n.len())
        .max()
        .unwrap_or(0)
        .max("NAME".len());
    let num_w = rows
        .iter()
        .map(|&(_, n)| n.to_string().len())
        .max()
        .unwrap_or(0)
        .max("NUMBER".len());
    println!("{:<name_w$} {:>num_w$}", "NAME", "NUMBER");
    for (name, num) in rows {
        println!("{:<name_w$} {:>num_w$}", name, num);
    }
}

// ── Architecture table ─────────────────────────────────────────────────────

/// The `Architecture` enum from C's src/basic/architecture.h, in declaration
/// order (the index is the enum id, which is `architectures`' sort key), mapped
/// to the name `architecture_to_string` produces.
const ARCH_NAMES: &[&str] = &[
    "alpha",       // 0  ALPHA
    "arc",         // 1  ARC
    "arc-be",      // 2  ARC_BE
    "arm",         // 3  ARM
    "arm64",       // 4  ARM64
    "arm64-be",    // 5  ARM64_BE
    "arm-be",      // 6  ARM_BE
    "cris",        // 7  CRIS
    "ia64",        // 8  IA64
    "loongarch64", // 9  LOONGARCH64
    "m68k",        // 10 M68K
    "mips",        // 11 MIPS
    "mips64",      // 12 MIPS64
    "mips64-le",   // 13 MIPS64_LE
    "mips-le",     // 14 MIPS_LE
    "nios2",       // 15 NIOS2
    "parisc",      // 16 PARISC
    "parisc64",    // 17 PARISC64
    "ppc",         // 18 PPC
    "ppc64",       // 19 PPC64
    "ppc64-le",    // 20 PPC64_LE
    "ppc-le",      // 21 PPC_LE
    "riscv32",     // 22 RISCV32
    "riscv64",     // 23 RISCV64
    "s390",        // 24 S390
    "s390x",       // 25 S390X
    "sh",          // 26 SH
    "sh64",        // 27 SH64
    "sparc",       // 28 SPARC
    "sparc64",     // 29 SPARC64
    "tilegx",      // 30 TILEGX
    "x86",         // 31 X86
    "x86-64",      // 32 X86_64
];

/// The native architecture (C's compile-time `native_architecture()`), and the
/// secondary personality if any (`ARCHITECTURE_SECONDARY`), as indices into
/// [`ARCH_NAMES`].
fn native_and_secondary_arch() -> (usize, Option<usize>) {
    // Index constants for readability.
    const ARM: usize = 3;
    const ARM64: usize = 4;
    const MIPS: usize = 11;
    const MIPS64: usize = 12;
    const PPC: usize = 18;
    const PPC64: usize = 19;
    const PPC64_LE: usize = 20;
    const PPC_LE: usize = 21;
    const S390: usize = 24;
    const S390X: usize = 25;
    const X86: usize = 31;
    const X86_64: usize = 32;

    if cfg!(target_arch = "x86_64") {
        (X86_64, Some(X86))
    } else if cfg!(target_arch = "x86") {
        (X86, None)
    } else if cfg!(target_arch = "aarch64") {
        (ARM64, Some(ARM))
    } else if cfg!(target_arch = "arm") {
        (ARM, None)
    } else if cfg!(target_arch = "powerpc64") {
        // Both endiannesses map PPC64<->PPC via the secondary personality.
        if cfg!(target_endian = "little") {
            (PPC64_LE, Some(PPC_LE))
        } else {
            (PPC64, Some(PPC))
        }
    } else if cfg!(target_arch = "s390x") {
        (S390X, Some(S390))
    } else if cfg!(target_arch = "mips64") {
        (MIPS64, Some(MIPS))
    } else if cfg!(target_arch = "riscv64") {
        (23, None)
    } else {
        // Unknown target: no native match, so every row is "foreign".
        (usize::MAX, None)
    }
}

/// The running kernel's architecture (C's `uname_architecture()`), from
/// `uname().machine`, as an index into [`ARCH_NAMES`] when recognized.
fn uname_arch() -> Option<usize> {
    let mut u: libc::utsname = unsafe { std::mem::zeroed() };
    if unsafe { libc::uname(&mut u) } != 0 {
        return None;
    }
    let machine: Vec<u8> = u
        .machine
        .iter()
        .take_while(|&&c| c != 0)
        .map(|&c| c as u8)
        .collect();
    let machine = String::from_utf8_lossy(&machine);
    // The common uname machine strings mapped to canonical architecture names.
    let name = match machine.as_ref() {
        "x86_64" => "x86-64",
        "i386" | "i486" | "i586" | "i686" => "x86",
        "aarch64" => "arm64",
        "aarch64_be" => "arm64-be",
        m if m.starts_with("armv") => "arm",
        "ppc64" => "ppc64",
        "ppc64le" => "ppc64-le",
        "s390x" => "s390x",
        "riscv64" => "riscv64",
        "loongarch64" => "loongarch64",
        "mips64" => "mips64",
        other => other,
    };
    ARCH_NAMES.iter().position(|&n| n == name)
}

fn cmd_architectures(args: &[String], json: Option<&str>) {
    let (native, secondary) = native_and_secondary_arch();
    let uname = uname_arch();

    // Resolve the architecture indices to show. C errors out (printing no table)
    // on the first unknown architecture; the full table is emitted in enum order
    // and an explicit list is sorted by the enum id (column 0).
    let rows: Vec<usize> = if args.is_empty() {
        (0..ARCH_NAMES.len()).collect()
    } else {
        let mut rows = Vec::with_capacity(args.len());
        for arg in args {
            let idx = match arg.as_str() {
                "native" => native,
                "uname" => uname.unwrap_or(usize::MAX),
                "secondary" => match secondary {
                    Some(s) => s,
                    None => {
                        eprintln!("No secondary architecture.");
                        std::process::exit(1);
                    }
                },
                name => match ARCH_NAMES.iter().position(|&n| n == name) {
                    Some(i) => i,
                    None => {
                        eprintln!("Architecture \"{arg}\" not known.");
                        std::process::exit(1);
                    }
                },
            };
            rows.push(idx);
        }
        rows.sort_unstable();
        rows
    };

    let support = |a: usize| -> &'static str {
        if a == native {
            "native"
        } else if Some(a) == uname {
            "uname"
        } else if Some(a) == secondary {
            "secondary"
        } else {
            "foreign"
        }
    };

    // --json: emit the underlying table as JSON. The C table has a hidden "id"
    // column (the architecture enum index, also the sort key) plus "name" and
    // "support"; all three appear in the JSON output.
    if let Some(mode) = json {
        let arr: Vec<serde_json::Value> = rows
            .iter()
            .map(|&a| {
                serde_json::json!({
                    "id": a,
                    "name": ARCH_NAMES[a],
                    "support": support(a),
                })
            })
            .collect();
        let val = serde_json::Value::Array(arr);
        let out = if mode == "pretty" {
            serde_json::to_string_pretty(&val).unwrap()
        } else {
            serde_json::to_string(&val).unwrap()
        };
        println!("{out}");
        return;
    }

    // C's table formatter sizes NAME to the widest name shown (never narrower
    // than the "NAME" header); SUPPORT is the trailing column.
    let name_w = rows
        .iter()
        .map(|&a| ARCH_NAMES[a].len())
        .max()
        .unwrap_or(0)
        .max("NAME".len());
    println!("{:<name_w$} SUPPORT", "NAME");
    for a in rows {
        println!("{:<name_w$} {}", ARCH_NAMES[a], support(a));
    }
}

// ── Filesystem sets ────────────────────────────────────────────────────────

// GENERATED from `systemd-analyze filesystems @<set>` (systemd 260.2). Do not
// hand-edit; the differential oracle validates it against C. See the frontier
// memory + src/basic/filesystem-sets.py for the upstream source of truth.
const FS_MAGICS: &[(&str, &[u64])] = &[
    ("adfs", &[0xadf5]),
    ("affs", &[0xadff]),
    ("afs", &[0x6b414653, 0x5346414f]),
    ("anon_inodefs", &[0x9041934]),
    ("apparmorfs", &[0x5a3c69f0]),
    ("autofs", &[0x187]),
    ("balloon-kvm", &[0x13661366]),
    ("bcachefs", &[0xca451a4e]),
    ("bdev", &[0x62646576]),
    ("binder", &[0x6c6f6f70]),
    ("binfmt_misc", &[0x42494e4d]),
    ("bpf", &[0xcafe4a11]),
    ("btrfs", &[0x9123683e]),
    ("btrfs_test_fs", &[0x73727279]),
    ("ceph", &[0xc36400]),
    ("cgroup", &[0x27e0eb]),
    ("cgroup2", &[0x63677270]),
    ("cifs", &[0xff534d42, 0xfe534d42]),
    ("coda", &[0x73757245]),
    ("configfs", &[0x62656570]),
    ("cpuset", &[0x27e0eb]),
    ("cramfs", &[0x28cd3d45]),
    ("dax", &[0x64646178]),
    ("debugfs", &[0x64626720]),
    ("devmem", &[0x454d444d]),
    ("devpts", &[0x1cd1]),
    ("devtmpfs", &[0x1021994]),
    ("dmabuf", &[0x444d4142]),
    ("ecryptfs", &[0xf15f]),
    ("efivarfs", &[0xde5e81e4]),
    ("efs", &[0x414a53]),
    ("erofs", &[0xe0f5e1e2]),
    ("exfat", &[0x2011bab0]),
    ("ext2", &[0xef53]),
    ("ext3", &[0xef53]),
    ("ext4", &[0xef53]),
    ("f2fs", &[0xf2f52010]),
    ("fuse", &[0x65735546]),
    ("fuseblk", &[0x65735546]),
    ("fusectl", &[0x65735543]),
    ("gfs", &[0x1161970]),
    ("gfs2", &[0x1161970]),
    ("gmem", &[0x474d454d]),
    ("hostfs", &[0xc0ffee]),
    ("hpfs", &[0xf995e849]),
    ("hugetlbfs", &[0x958458f6]),
    ("iso9660", &[0x9660]),
    ("jffs2", &[0x72b6]),
    ("minix", &[0x137f, 0x138f, 0x2468, 0x2478, 0x4d5a]),
    ("mqueue", &[0x19800202]),
    ("msdos", &[0x4d44]),
    ("ncp", &[0x564c]),
    ("ncpfs", &[0x564c]),
    ("nfs", &[0x6969]),
    ("nfs4", &[0x6969]),
    ("nilfs2", &[0x3434]),
    ("nsfs", &[0x6e736673]),
    ("ntfs", &[0x5346544e]),
    ("ntfs3", &[0x7366746e]),
    ("nullfs", &[0x4e554c4c]),
    ("ocfs2", &[0x7461636f]),
    ("openpromfs", &[0x9fa1]),
    ("orangefs", &[0x20030529]),
    ("overlay", &[0x794c7630]),
    ("pidfs", &[0x50494446]),
    ("pipefs", &[0x50495045]),
    ("ppc-cmm", &[0xc7571590]),
    ("proc", &[0x9fa0]),
    ("pstore", &[0x6165676c]),
    ("pvfs2", &[0x20030529]),
    ("qnx4", &[0x2f]),
    ("qnx6", &[0x68191122]),
    ("ramfs", &[0x858458f6]),
    ("reiserfs", &[0x52654973]),
    ("resctrl", &[0x7655821]),
    ("rpc_pipefs", &[0x67596969]),
    ("secretmem", &[0x5345434d]),
    ("securityfs", &[0x73636673]),
    ("selinuxfs", &[0xf97cff8c]),
    ("shiftfs", &[0x6a656a62]),
    ("smackfs", &[0x43415d53]),
    ("smb3", &[0xff534d42]),
    ("smbfs", &[0x517b]),
    ("sockfs", &[0x534f434b]),
    ("squashfs", &[0x73717368]),
    ("sysfs", &[0x62656572]),
    ("tmpfs", &[0x1021994]),
    ("tracefs", &[0x74726163]),
    ("udf", &[0x15013346]),
    ("usbdevfs", &[0x9fa2]),
    ("v9fs", &[0x1021997]),
    ("vboxsf", &[0x786f4256]),
    ("vfat", &[0x4d44]),
    ("xenfs", &[0xabba1974]),
    ("xfs", &[0x58465342]),
    ("z3fold", &[0x33]),
    ("zonefs", &[0x5a4f4653]),
    ("zsmalloc", &[0x58295829]),
];

const MAGIC_OWNER: &[(u64, &str)] = &[
    (0x2f, "qnx4"),
    (0x33, "z3fold"),
    (0x187, "autofs"),
    (0x137f, "minix"),
    (0x138f, "minix"),
    (0x1cd1, "devpts"),
    (0x2468, "minix"),
    (0x2478, "minix"),
    (0x3434, "nilfs2"),
    (0x4d44, "vfat"),
    (0x4d5a, "minix"),
    (0x517b, "smbfs"),
    (0x564c, "ncpfs"),
    (0x6969, "nfs4"),
    (0x72b6, "jffs2"),
    (0x9660, "iso9660"),
    (0x9fa0, "proc"),
    (0x9fa1, "openpromfs"),
    (0x9fa2, "usbdevfs"),
    (0xadf5, "adfs"),
    (0xadff, "affs"),
    (0xef53, "ext4"),
    (0xf15f, "ecryptfs"),
    (0x27e0eb, "cgroup"),
    (0x414a53, "efs"),
    (0xc0ffee, "hostfs"),
    (0xc36400, "ceph"),
    (0x1021994, "tmpfs"),
    (0x1021997, "v9fs"),
    (0x1161970, "gfs2"),
    (0x7655821, "resctrl"),
    (0x9041934, "anon_inodefs"),
    (0x13661366, "balloon-kvm"),
    (0x15013346, "udf"),
    (0x19800202, "mqueue"),
    (0x20030529, "orangefs"),
    (0x2011bab0, "exfat"),
    (0x28cd3d45, "cramfs"),
    (0x42494e4d, "binfmt_misc"),
    (0x43415d53, "smackfs"),
    (0x444d4142, "dmabuf"),
    (0x454d444d, "devmem"),
    (0x474d454d, "gmem"),
    (0x4e554c4c, "nullfs"),
    (0x50494446, "pidfs"),
    (0x50495045, "pipefs"),
    (0x52654973, "reiserfs"),
    (0x5345434d, "secretmem"),
    (0x5346414f, "afs"),
    (0x5346544e, "ntfs"),
    (0x534f434b, "sockfs"),
    (0x58295829, "zsmalloc"),
    (0x58465342, "xfs"),
    (0x5a3c69f0, "apparmorfs"),
    (0x5a4f4653, "zonefs"),
    (0x6165676c, "pstore"),
    (0x62646576, "bdev"),
    (0x62656570, "configfs"),
    (0x62656572, "sysfs"),
    (0x63677270, "cgroup2"),
    (0x64626720, "debugfs"),
    (0x64646178, "dax"),
    (0x65735543, "fusectl"),
    (0x65735546, "fuse"),
    (0x67596969, "rpc_pipefs"),
    (0x68191122, "qnx6"),
    (0x6a656a62, "shiftfs"),
    (0x6b414653, "afs"),
    (0x6c6f6f70, "binder"),
    (0x6e736673, "nsfs"),
    (0x73636673, "securityfs"),
    (0x7366746e, "ntfs3"),
    (0x73717368, "squashfs"),
    (0x73727279, "btrfs_test_fs"),
    (0x73757245, "coda"),
    (0x7461636f, "ocfs2"),
    (0x74726163, "tracefs"),
    (0x786f4256, "vboxsf"),
    (0x794c7630, "overlay"),
    (0x858458f6, "ramfs"),
    (0x9123683e, "btrfs"),
    (0x958458f6, "hugetlbfs"),
    (0xabba1974, "xenfs"),
    (0xc7571590, "ppc-cmm"),
    (0xca451a4e, "bcachefs"),
    (0xcafe4a11, "bpf"),
    (0xde5e81e4, "efivarfs"),
    (0xe0f5e1e2, "erofs"),
    (0xf2f52010, "f2fs"),
    (0xf97cff8c, "selinuxfs"),
    (0xf995e849, "hpfs"),
    (0xfe534d42, "cifs"),
    (0xff534d42, "cifs"),
];

const FS_SETS: &[(&str, &str, &[&str])] = &[
    (
        "@basic-api",
        "Basic filesystem API",
        &[
            "cgroup", "cgroup2", "devpts", "devtmpfs", "mqueue", "proc", "sysfs",
        ],
    ),
    (
        "@anonymous",
        "Anonymous inodes",
        &["anon_inodefs", "pipefs", "sockfs"],
    ),
    (
        "@application",
        "Application virtual filesystems",
        &["autofs", "fuse", "overlay"],
    ),
    (
        "@auxiliary-api",
        "Auxiliary filesystem API",
        &[
            "binfmt_misc",
            "configfs",
            "efivarfs",
            "fusectl",
            "hugetlbfs",
            "rpc_pipefs",
            "securityfs",
        ],
    ),
    (
        "@common-block",
        "Common block device filesystems",
        &[
            "btrfs", "erofs", "exfat", "ext4", "f2fs", "iso9660", "ntfs3", "squashfs", "udf",
            "vfat", "xfs",
        ],
    ),
    (
        "@historical-block",
        "Historical block device filesystems",
        &["ext2", "ext3", "minix"],
    ),
    (
        "@network",
        "Well-known network filesystems",
        &[
            "afs", "ceph", "cifs", "gfs", "gfs2", "ncp", "ncpfs", "nfs", "nfs4", "ocfs2",
            "orangefs", "pvfs2", "smb3", "smbfs",
        ],
    ),
    (
        "@privileged-api",
        "Privileged filesystem API",
        &["bpf", "debugfs", "pstore", "tracefs"],
    ),
    (
        "@security",
        "Security/MAC API VFS",
        &["apparmorfs", "selinuxfs", "smackfs"],
    ),
    ("@temporary", "Temporary filesystems", &["ramfs", "tmpfs"]),
    (
        "@known",
        "All known filesystems declared in the kernel",
        &[
            "apparmorfs",
            "adfs",
            "affs",
            "afs",
            "anon_inodefs",
            "autofs",
            "balloon-kvm",
            "bcachefs",
            "bdev",
            "binder",
            "binfmt_misc",
            "bpf",
            "btrfs",
            "btrfs_test_fs",
            "cpuset",
            "ceph",
            "cgroup2",
            "cgroup",
            "cifs",
            "coda",
            "configfs",
            "cramfs",
            "dax",
            "debugfs",
            "devmem",
            "devpts",
            "devtmpfs",
            "dmabuf",
            "ecryptfs",
            "efivarfs",
            "efs",
            "erofs",
            "ext2",
            "ext3",
            "ext4",
            "exfat",
            "f2fs",
            "fuseblk",
            "fuse",
            "fusectl",
            "gfs",
            "gfs2",
            "gmem",
            "hostfs",
            "hpfs",
            "hugetlbfs",
            "iso9660",
            "jffs2",
            "minix",
            "mqueue",
            "msdos",
            "ncp",
            "ncpfs",
            "nfs",
            "nfs4",
            "nilfs2",
            "nsfs",
            "ntfs",
            "ntfs3",
            "nullfs",
            "ocfs2",
            "openpromfs",
            "orangefs",
            "overlay",
            "pidfs",
            "pipefs",
            "ppc-cmm",
            "proc",
            "pstore",
            "pvfs2",
            "qnx4",
            "qnx6",
            "ramfs",
            "resctrl",
            "reiserfs",
            "rpc_pipefs",
            "secretmem",
            "securityfs",
            "selinuxfs",
            "shiftfs",
            "smackfs",
            "smb3",
            "smbfs",
            "sockfs",
            "squashfs",
            "sysfs",
            "tmpfs",
            "tracefs",
            "udf",
            "usbdevfs",
            "vboxsf",
            "vfat",
            "v9fs",
            "xenfs",
            "xfs",
            "z3fold",
            "zonefs",
            "zsmalloc",
        ],
    ),
];

/// Look up a filesystem's magic numbers (empty if unknown).
fn fs_magics(fs: &str) -> &'static [u64] {
    FS_MAGICS
        .iter()
        .find(|(f, _)| *f == fs)
        .map(|(_, m)| *m)
        .unwrap_or(&[])
}

/// The canonical owner filesystem of a magic (C's fs_type_to_string), used for
/// the "[owner]" alias notation.
fn magic_owner(magic: u64) -> Option<&'static str> {
    MAGIC_OWNER
        .iter()
        .find(|(m, _)| *m == magic)
        .map(|(_, o)| *o)
}

/// A filesystem is "primary" if it owns at least one of its magics.
fn fs_is_primary(fs: &str) -> bool {
    fs_magics(fs).iter().any(|&m| magic_owner(m) == Some(fs))
}

/// Render one filesystem set exactly like C's dump_filesystem_set.
fn dump_filesystem_set(name: &str, comment: &str, members: &[&str]) {
    println!("{name}");
    println!("    # {comment}");
    for &fs in members {
        // A nested "@set" reference (none are currently defined) prints as-is.
        if fs.starts_with('@') {
            println!("    {fs}");
            continue;
        }
        print!("    {fs}");
        let magics = fs_magics(fs);
        for (i, &m) in magics.iter().enumerate() {
            print!("{}", if i == 0 { " (magic: " } else { ", " });
            print!("0x{m:x}");
            if let Some(owner) = magic_owner(m)
                && owner != fs
            {
                print!("[{owner}]");
            }
            if i + 1 == magics.len() {
                print!(")");
            }
        }
        println!();
    }
}

fn cmd_filesystems(args: &[String]) {
    use std::collections::BTreeSet;

    if !args.is_empty() {
        // Explicit set(s): error out on the first unknown one (C's ENOENT path).
        for (i, name) in args.iter().enumerate() {
            if i > 0 {
                println!();
            }
            match FS_SETS.iter().find(|(n, _, _)| *n == name.as_str()) {
                Some(&(n, c, m)) => dump_filesystem_set(n, c, m),
                None => {
                    eprintln!("Filesystem set \"{name}\" not found.");
                    std::process::exit(1);
                }
            }
        }
        return;
    }

    // Full listing: every set, then the ungrouped and unlisted sections.
    for (i, &(n, c, m)) in FS_SETS.iter().enumerate() {
        if i > 0 {
            println!();
        }
        dump_filesystem_set(n, c, m);
    }

    // "Ungrouped": @known members not in any *other* group, primary only.
    let known_members = FS_SETS.last().map(|(_, _, m)| *m).unwrap_or(&[]);
    let grouped: BTreeSet<&str> = FS_SETS[..FS_SETS.len().saturating_sub(1)]
        .iter()
        .flat_map(|(_, _, m)| m.iter().copied())
        .collect();
    let mut ungrouped: Vec<&str> = known_members
        .iter()
        .copied()
        .filter(|fs| !grouped.contains(fs) && fs_is_primary(fs))
        .collect();
    ungrouped.sort_unstable();
    println!();
    println!(
        "# Ungrouped filesystems (known but not included in any of the groups except @known):"
    );
    for fs in ungrouped {
        println!("#   {fs}");
    }

    // "Unlisted": filesystems the local kernel knows that are in no group at
    // all. Host-dependent; shown only when non-empty (matching C).
    if let Ok(content) = std::fs::read_to_string("/proc/filesystems") {
        let all_grouped: BTreeSet<&str> = FS_SETS
            .iter()
            .flat_map(|(_, _, m)| m.iter().copied())
            .collect();
        let mut unlisted: Vec<String> = content
            .lines()
            .filter_map(|l| l.split_once('\t').map(|(_, name)| name.trim().to_string()))
            .filter(|name| !all_grouped.contains(name.as_str()))
            .collect();
        unlisted.sort();
        unlisted.dedup();
        if !unlisted.is_empty() {
            println!();
            println!(
                "# Unlisted filesystems (available to the local kernel, but not included in any of the groups listed above):"
            );
            for fs in unlisted {
                println!("#   {fs}");
            }
        }
    }
}

// ── Syscall filter sets ────────────────────────────────────────────────────

// GENERATED from `systemd-analyze syscall-filter @<set>` (systemd 260.2). Do
// not hand-edit; the differential oracle validates it against C.
const SYSCALL_SETS: &[(&str, &str, &[&str])] = &[
    (
        "@default",
        "System calls that are always permitted",
        &[
            "@sandbox",
            "arch_prctl",
            "brk",
            "cacheflush",
            "clock_getres",
            "clock_getres_time64",
            "clock_gettime",
            "clock_gettime64",
            "clock_nanosleep",
            "clock_nanosleep_time64",
            "execve",
            "exit",
            "exit_group",
            "futex",
            "futex_time64",
            "futex_waitv",
            "get_robust_list",
            "get_thread_area",
            "getegid",
            "getegid32",
            "geteuid",
            "geteuid32",
            "getgid",
            "getgid32",
            "getgroups",
            "getgroups32",
            "getpgid",
            "getpgrp",
            "getpid",
            "getppid",
            "getrandom",
            "getresgid",
            "getresgid32",
            "getresuid",
            "getresuid32",
            "getrlimit",
            "getsid",
            "gettid",
            "gettimeofday",
            "getuid",
            "getuid32",
            "lsm_get_self_attr",
            "lsm_list_modules",
            "membarrier",
            "mmap",
            "mmap2",
            "mprotect",
            "mseal",
            "munmap",
            "nanosleep",
            "pause",
            "prlimit64",
            "restart_syscall",
            "riscv_flush_icache",
            "riscv_hwprobe",
            "rseq",
            "rt_sigreturn",
            "sched_getaffinity",
            "sched_yield",
            "set_robust_list",
            "set_thread_area",
            "set_tid_address",
            "set_tls",
            "sigreturn",
            "time",
            "ugetrlimit",
            "uretprobe",
        ],
    ),
    (
        "@aio",
        "Asynchronous IO",
        &[
            "io_cancel",
            "io_destroy",
            "io_getevents",
            "io_pgetevents",
            "io_pgetevents_time64",
            "io_setup",
            "io_submit",
            "io_uring_enter",
            "io_uring_register",
            "io_uring_setup",
        ],
    ),
    (
        "@basic-io",
        "Basic IO",
        &[
            "_llseek",
            "close",
            "close_range",
            "dup",
            "dup2",
            "dup3",
            "llseek",
            "lseek",
            "pread64",
            "preadv",
            "preadv2",
            "pwrite64",
            "pwritev",
            "pwritev2",
            "read",
            "readv",
            "write",
            "writev",
        ],
    ),
    (
        "@chown",
        "Change ownership of files and directories",
        &[
            "chown", "chown32", "fchown", "fchown32", "fchownat", "lchown", "lchown32",
        ],
    ),
    (
        "@clock",
        "Change the system time",
        &[
            "adjtimex",
            "clock_adjtime",
            "clock_adjtime64",
            "clock_settime",
            "clock_settime64",
            "settimeofday",
        ],
    ),
    (
        "@cpu-emulation",
        "System calls for CPU emulation functionality",
        &[
            "modify_ldt",
            "subpage_prot",
            "switch_endian",
            "vm86",
            "vm86old",
        ],
    ),
    (
        "@debug",
        "Debugging, performance monitoring and tracing functionality",
        &[
            "lookup_dcookie",
            "perf_event_open",
            "pidfd_getfd",
            "ptrace",
            "rtas",
            "s390_runtime_instr",
            "sys_debug_setcontext",
        ],
    ),
    (
        "@file-system",
        "File system operations",
        &[
            "access",
            "chdir",
            "chmod",
            "close",
            "creat",
            "faccessat",
            "faccessat2",
            "fallocate",
            "fchdir",
            "fchmod",
            "fchmodat",
            "fchmodat2",
            "fcntl",
            "fcntl64",
            "fgetxattr",
            "file_getattr",
            "file_setattr",
            "flistxattr",
            "fremovexattr",
            "fsetxattr",
            "fstat",
            "fstat64",
            "fstatat",
            "fstatat64",
            "fstatfs",
            "fstatfs64",
            "ftruncate",
            "ftruncate64",
            "futimesat",
            "getcwd",
            "getdents",
            "getdents64",
            "getxattr",
            "getxattrat",
            "inotify_add_watch",
            "inotify_init",
            "inotify_init1",
            "inotify_rm_watch",
            "lgetxattr",
            "link",
            "linkat",
            "listmount",
            "listxattr",
            "listxattrat",
            "llistxattr",
            "lremovexattr",
            "lsetxattr",
            "lstat",
            "lstat64",
            "mkdir",
            "mkdirat",
            "mknod",
            "mknodat",
            "newfstat",
            "newfstatat",
            "oldfstat",
            "oldlstat",
            "oldstat",
            "open",
            "open_tree",
            "openat",
            "openat2",
            "readlink",
            "readlinkat",
            "removexattr",
            "removexattrat",
            "rename",
            "renameat",
            "renameat2",
            "rmdir",
            "setxattr",
            "setxattrat",
            "stat",
            "stat64",
            "statfs",
            "statfs64",
            "statmount",
            "statx",
            "symlink",
            "symlinkat",
            "truncate",
            "truncate64",
            "unlink",
            "unlinkat",
            "utime",
            "utimensat",
            "utimensat_time64",
            "utimes",
        ],
    ),
    (
        "@io-event",
        "Event loop system calls",
        &[
            "_newselect",
            "epoll_create",
            "epoll_create1",
            "epoll_ctl",
            "epoll_ctl_old",
            "epoll_pwait",
            "epoll_pwait2",
            "epoll_wait",
            "epoll_wait_old",
            "eventfd",
            "eventfd2",
            "poll",
            "ppoll",
            "ppoll_time64",
            "pselect6",
            "pselect6_time64",
            "select",
        ],
    ),
    (
        "@ipc",
        "SysV IPC, POSIX Message Queues or other IPC",
        &[
            "ipc",
            "memfd_create",
            "mq_getsetattr",
            "mq_notify",
            "mq_open",
            "mq_timedreceive",
            "mq_timedreceive_time64",
            "mq_timedsend",
            "mq_timedsend_time64",
            "mq_unlink",
            "msgctl",
            "msgget",
            "msgrcv",
            "msgsnd",
            "pipe",
            "pipe2",
            "process_madvise",
            "process_vm_readv",
            "process_vm_writev",
            "semctl",
            "semget",
            "semop",
            "semtimedop",
            "semtimedop_time64",
            "shmat",
            "shmctl",
            "shmdt",
            "shmget",
        ],
    ),
    (
        "@keyring",
        "Kernel keyring access",
        &["add_key", "keyctl", "request_key"],
    ),
    (
        "@memlock",
        "Memory locking control",
        &["mlock", "mlock2", "mlockall", "munlock", "munlockall"],
    ),
    (
        "@module",
        "Loading and unloading of kernel modules",
        &["delete_module", "finit_module", "init_module"],
    ),
    (
        "@mount",
        "Mounting and unmounting of file systems",
        &[
            "chroot",
            "fsconfig",
            "fsmount",
            "fsopen",
            "fspick",
            "mount",
            "mount_setattr",
            "move_mount",
            "open_tree_attr",
            "pivot_root",
            "umount",
            "umount2",
        ],
    ),
    (
        "@network-io",
        "Network or Unix socket IO, should not be needed if not network facing",
        &[
            "accept",
            "accept4",
            "bind",
            "connect",
            "getpeername",
            "getsockname",
            "getsockopt",
            "listen",
            "recv",
            "recvfrom",
            "recvmmsg",
            "recvmmsg_time64",
            "recvmsg",
            "send",
            "sendmmsg",
            "sendmsg",
            "sendto",
            "setsockopt",
            "shutdown",
            "socket",
            "socketcall",
            "socketpair",
        ],
    ),
    (
        "@obsolete",
        "Unusual, obsolete or unimplemented system calls",
        &[
            "_sysctl",
            "afs_syscall",
            "bdflush",
            "break",
            "create_module",
            "ftime",
            "get_kernel_syms",
            "getpmsg",
            "gtty",
            "idle",
            "lock",
            "mpx",
            "prof",
            "profil",
            "putpmsg",
            "query_module",
            "security",
            "sgetmask",
            "ssetmask",
            "stime",
            "stty",
            "sysfs",
            "tuxcall",
            "ulimit",
            "uselib",
            "ustat",
            "vserver",
        ],
    ),
    (
        "@pkey",
        "System calls used for memory protection keys",
        &["pkey_alloc", "pkey_free", "pkey_mprotect"],
    ),
    (
        "@privileged",
        "All system calls which need super-user capabilities",
        &[
            "@chown",
            "@clock",
            "@module",
            "@raw-io",
            "@reboot",
            "@swap",
            "_sysctl",
            "acct",
            "bpf",
            "capset",
            "chroot",
            "fanotify_init",
            "fanotify_mark",
            "nfsservctl",
            "open_by_handle_at",
            "pivot_root",
            "quotactl",
            "quotactl_fd",
            "setdomainname",
            "setfsuid",
            "setfsuid32",
            "setgroups",
            "setgroups32",
            "sethostname",
            "setresuid",
            "setresuid32",
            "setreuid",
            "setreuid32",
            "setuid",
            "setuid32",
            "vhangup",
        ],
    ),
    (
        "@process",
        "Process control, execution, namespacing operations",
        &[
            "capget",
            "clone",
            "clone3",
            "execveat",
            "fork",
            "getrusage",
            "kill",
            "pidfd_open",
            "pidfd_send_signal",
            "prctl",
            "rt_sigqueueinfo",
            "rt_tgsigqueueinfo",
            "setns",
            "swapcontext",
            "tgkill",
            "times",
            "tkill",
            "unshare",
            "vfork",
            "wait4",
            "waitid",
            "waitpid",
        ],
    ),
    (
        "@raw-io",
        "Raw I/O port access",
        &[
            "ioperm",
            "iopl",
            "pciconfig_iobase",
            "pciconfig_read",
            "pciconfig_write",
            "s390_pci_mmio_read",
            "s390_pci_mmio_write",
        ],
    ),
    (
        "@reboot",
        "Reboot and reboot preparation/kexec",
        &["kexec_file_load", "kexec_load", "reboot"],
    ),
    (
        "@resources",
        "Alter resource settings",
        &[
            "ioprio_set",
            "mbind",
            "migrate_pages",
            "move_pages",
            "nice",
            "sched_setaffinity",
            "sched_setattr",
            "sched_setparam",
            "sched_setscheduler",
            "set_mempolicy",
            "set_mempolicy_home_node",
            "setpriority",
            "setrlimit",
        ],
    ),
    (
        "@sandbox",
        "Sandbox functionality",
        &[
            "landlock_add_rule",
            "landlock_create_ruleset",
            "landlock_restrict_self",
            "seccomp",
        ],
    ),
    (
        "@setuid",
        "Operations for changing user/group credentials",
        &[
            "setgid",
            "setgid32",
            "setgroups",
            "setgroups32",
            "setregid",
            "setregid32",
            "setresgid",
            "setresgid32",
            "setresuid",
            "setresuid32",
            "setreuid",
            "setreuid32",
            "setuid",
            "setuid32",
        ],
    ),
    (
        "@signal",
        "Process signal handling",
        &[
            "rt_sigaction",
            "rt_sigpending",
            "rt_sigprocmask",
            "rt_sigsuspend",
            "rt_sigtimedwait",
            "rt_sigtimedwait_time64",
            "sigaction",
            "sigaltstack",
            "signal",
            "signalfd",
            "signalfd4",
            "sigpending",
            "sigprocmask",
            "sigsuspend",
        ],
    ),
    (
        "@swap",
        "Enable/disable swap devices",
        &["swapoff", "swapon"],
    ),
    (
        "@sync",
        "Synchronize files and memory to storage",
        &[
            "fdatasync",
            "fsync",
            "msync",
            "sync",
            "sync_file_range",
            "sync_file_range2",
            "syncfs",
        ],
    ),
    (
        "@system-service",
        "General system service operations",
        &[
            "@aio",
            "@basic-io",
            "@chown",
            "@default",
            "@file-system",
            "@io-event",
            "@ipc",
            "@keyring",
            "@memlock",
            "@network-io",
            "@process",
            "@resources",
            "@setuid",
            "@signal",
            "@sync",
            "@timer",
            "arm_fadvise64_64",
            "capget",
            "capset",
            "copy_file_range",
            "fadvise64",
            "fadvise64_64",
            "flock",
            "get_mempolicy",
            "getcpu",
            "getpriority",
            "ioctl",
            "ioprio_get",
            "kcmp",
            "madvise",
            "mremap",
            "name_to_handle_at",
            "oldolduname",
            "olduname",
            "personality",
            "readahead",
            "readdir",
            "remap_file_pages",
            "sched_get_priority_max",
            "sched_get_priority_min",
            "sched_getattr",
            "sched_getparam",
            "sched_getscheduler",
            "sched_rr_get_interval",
            "sched_rr_get_interval_time64",
            "sched_yield",
            "sendfile",
            "sendfile64",
            "setfsgid",
            "setfsgid32",
            "setfsuid",
            "setfsuid32",
            "setpgid",
            "setsid",
            "splice",
            "sysinfo",
            "tee",
            "umask",
            "uname",
            "userfaultfd",
            "vmsplice",
        ],
    ),
    (
        "@timer",
        "Schedule operations by time",
        &[
            "alarm",
            "getitimer",
            "setitimer",
            "timer_create",
            "timer_delete",
            "timer_getoverrun",
            "timer_gettime",
            "timer_gettime64",
            "timer_settime",
            "timer_settime64",
            "timerfd_create",
            "timerfd_gettime",
            "timerfd_gettime64",
            "timerfd_settime",
            "timerfd_settime64",
            "times",
        ],
    ),
    (
        "@known",
        "All known syscalls declared in the kernel",
        &[
            "@obsolete",
            "_llseek",
            "_newselect",
            "accept",
            "accept4",
            "access",
            "acct",
            "add_key",
            "adjtimex",
            "alarm",
            "arc_gettls",
            "arc_settls",
            "arc_usr_cmpxchg",
            "arch_prctl",
            "arm_fadvise64_64",
            "atomic_barrier",
            "atomic_cmpxchg_32",
            "bind",
            "bpf",
            "breakpoint",
            "brk",
            "cachectl",
            "cacheflush",
            "cachestat",
            "capget",
            "capset",
            "chdir",
            "chmod",
            "chown",
            "chown32",
            "chroot",
            "clock_adjtime",
            "clock_adjtime64",
            "clock_getres",
            "clock_getres_time64",
            "clock_gettime",
            "clock_gettime64",
            "clock_nanosleep",
            "clock_nanosleep_time64",
            "clock_settime",
            "clock_settime64",
            "clone",
            "clone3",
            "close",
            "close_range",
            "connect",
            "copy_file_range",
            "creat",
            "delete_module",
            "dipc",
            "dup",
            "dup2",
            "dup3",
            "epoll_create",
            "epoll_create1",
            "epoll_ctl",
            "epoll_ctl_old",
            "epoll_pwait",
            "epoll_pwait2",
            "epoll_wait",
            "epoll_wait_old",
            "eventfd",
            "eventfd2",
            "exec_with_loader",
            "execv",
            "execve",
            "execveat",
            "exit",
            "exit_group",
            "faccessat",
            "faccessat2",
            "fadvise64",
            "fadvise64_64",
            "fallocate",
            "fanotify_init",
            "fanotify_mark",
            "fchdir",
            "fchmod",
            "fchmodat",
            "fchmodat2",
            "fchown",
            "fchown32",
            "fchownat",
            "fcntl",
            "fcntl64",
            "fdatasync",
            "fgetxattr",
            "file_getattr",
            "file_setattr",
            "finit_module",
            "flistxattr",
            "flock",
            "fork",
            "fremovexattr",
            "fsconfig",
            "fsetxattr",
            "fsmount",
            "fsopen",
            "fspick",
            "fstat",
            "fstat64",
            "fstatat64",
            "fstatfs",
            "fstatfs64",
            "fsync",
            "ftruncate",
            "ftruncate64",
            "futex",
            "futex_requeue",
            "futex_time64",
            "futex_wait",
            "futex_waitv",
            "futex_wake",
            "futimesat",
            "get_mempolicy",
            "get_robust_list",
            "get_thread_area",
            "get_tls",
            "getcpu",
            "getcwd",
            "getdents",
            "getdents64",
            "getdomainname",
            "getdtablesize",
            "getegid",
            "getegid32",
            "geteuid",
            "geteuid32",
            "getgid",
            "getgid32",
            "getgroups",
            "getgroups32",
            "gethostname",
            "getitimer",
            "getpagesize",
            "getpeername",
            "getpgid",
            "getpgrp",
            "getpid",
            "getppid",
            "getpriority",
            "getrandom",
            "getresgid",
            "getresgid32",
            "getresuid",
            "getresuid32",
            "getrlimit",
            "getrusage",
            "getsid",
            "getsockname",
            "getsockopt",
            "gettid",
            "gettimeofday",
            "getuid",
            "getuid32",
            "getxattr",
            "getxattrat",
            "getxgid",
            "getxpid",
            "getxuid",
            "init_module",
            "inotify_add_watch",
            "inotify_init",
            "inotify_init1",
            "inotify_rm_watch",
            "io_cancel",
            "io_destroy",
            "io_getevents",
            "io_pgetevents",
            "io_pgetevents_time64",
            "io_setup",
            "io_submit",
            "io_uring_enter",
            "io_uring_register",
            "io_uring_setup",
            "ioctl",
            "ioperm",
            "iopl",
            "ioprio_get",
            "ioprio_set",
            "ipc",
            "kcmp",
            "kern_features",
            "kexec_file_load",
            "kexec_load",
            "keyctl",
            "kill",
            "landlock_add_rule",
            "landlock_create_ruleset",
            "landlock_restrict_self",
            "lchown",
            "lchown32",
            "lgetxattr",
            "link",
            "linkat",
            "listen",
            "listmount",
            "listns",
            "listxattr",
            "listxattrat",
            "llistxattr",
            "llseek",
            "lookup_dcookie",
            "lremovexattr",
            "lseek",
            "lsetxattr",
            "lsm_get_self_attr",
            "lsm_list_modules",
            "lsm_set_self_attr",
            "lstat",
            "lstat64",
            "madvise",
            "map_shadow_stack",
            "mbind",
            "membarrier",
            "memfd_create",
            "memfd_secret",
            "memory_ordering",
            "migrate_pages",
            "mincore",
            "mkdir",
            "mkdirat",
            "mknod",
            "mknodat",
            "mlock",
            "mlock2",
            "mlockall",
            "mmap",
            "mmap2",
            "modify_ldt",
            "mount",
            "mount_setattr",
            "move_mount",
            "move_pages",
            "mprotect",
            "mq_getsetattr",
            "mq_notify",
            "mq_open",
            "mq_timedreceive",
            "mq_timedreceive_time64",
            "mq_timedsend",
            "mq_timedsend_time64",
            "mq_unlink",
            "mremap",
            "mseal",
            "msgctl",
            "msgget",
            "msgrcv",
            "msgsnd",
            "msync",
            "multiplexer",
            "munlock",
            "munlockall",
            "munmap",
            "name_to_handle_at",
            "nanosleep",
            "newfstatat",
            "nice",
            "old_adjtimex",
            "oldfstat",
            "oldlstat",
            "oldolduname",
            "oldstat",
            "oldumount",
            "olduname",
            "open",
            "open_by_handle_at",
            "open_tree",
            "open_tree_attr",
            "openat",
            "openat2",
            "or1k_atomic",
            "osf_fstat",
            "osf_fstatfs",
            "osf_fstatfs64",
            "osf_getdirentries",
            "osf_getdomainname",
            "osf_getitimer",
            "osf_getrusage",
            "osf_getsysinfo",
            "osf_gettimeofday",
            "osf_lstat",
            "osf_mount",
            "osf_proplist_syscall",
            "osf_select",
            "osf_set_program_attributes",
            "osf_setitimer",
            "osf_setsysinfo",
            "osf_settimeofday",
            "osf_shmat",
            "osf_sigprocmask",
            "osf_sigstack",
            "osf_stat",
            "osf_statfs",
            "osf_statfs64",
            "osf_swapon",
            "osf_syscall",
            "osf_sysinfo",
            "osf_usleep_thread",
            "osf_utimes",
            "osf_utsname",
            "osf_wait4",
            "pause",
            "pciconfig_iobase",
            "pciconfig_read",
            "pciconfig_write",
            "perf_event_open",
            "perfctr",
            "personality",
            "pidfd_getfd",
            "pidfd_open",
            "pidfd_send_signal",
            "pipe",
            "pipe2",
            "pivot_root",
            "pkey_alloc",
            "pkey_free",
            "pkey_mprotect",
            "poll",
            "ppoll",
            "ppoll_time64",
            "prctl",
            "pread64",
            "preadv",
            "preadv2",
            "prlimit64",
            "process_madvise",
            "process_mrelease",
            "process_vm_readv",
            "process_vm_writev",
            "pselect6",
            "pselect6_time64",
            "ptrace",
            "pwrite64",
            "pwritev",
            "pwritev2",
            "quotactl",
            "quotactl_fd",
            "read",
            "readahead",
            "readdir",
            "readlink",
            "readlinkat",
            "readv",
            "reboot",
            "recv",
            "recvfrom",
            "recvmmsg",
            "recvmmsg_time64",
            "recvmsg",
            "remap_file_pages",
            "removexattr",
            "removexattrat",
            "rename",
            "renameat",
            "renameat2",
            "request_key",
            "restart_syscall",
            "riscv_flush_icache",
            "riscv_hwprobe",
            "rmdir",
            "rseq",
            "rt_sigaction",
            "rt_sigpending",
            "rt_sigprocmask",
            "rt_sigqueueinfo",
            "rt_sigreturn",
            "rt_sigsuspend",
            "rt_sigtimedwait",
            "rt_sigtimedwait_time64",
            "rt_tgsigqueueinfo",
            "rtas",
            "s390_guarded_storage",
            "s390_pci_mmio_read",
            "s390_pci_mmio_write",
            "s390_runtime_instr",
            "s390_sthyi",
            "sched_get_affinity",
            "sched_get_priority_max",
            "sched_get_priority_min",
            "sched_getaffinity",
            "sched_getattr",
            "sched_getparam",
            "sched_getscheduler",
            "sched_rr_get_interval",
            "sched_rr_get_interval_time64",
            "sched_set_affinity",
            "sched_setaffinity",
            "sched_setattr",
            "sched_setparam",
            "sched_setscheduler",
            "sched_yield",
            "seccomp",
            "select",
            "semctl",
            "semget",
            "semop",
            "semtimedop",
            "semtimedop_time64",
            "send",
            "sendfile",
            "sendfile64",
            "sendmmsg",
            "sendmsg",
            "sendto",
            "set_mempolicy",
            "set_mempolicy_home_node",
            "set_robust_list",
            "set_thread_area",
            "set_tid_address",
            "set_tls",
            "setdomainname",
            "setfsgid",
            "setfsgid32",
            "setfsuid",
            "setfsuid32",
            "setgid",
            "setgid32",
            "setgroups",
            "setgroups32",
            "sethae",
            "sethostname",
            "setitimer",
            "setns",
            "setpgid",
            "setpgrp",
            "setpriority",
            "setregid",
            "setregid32",
            "setresgid",
            "setresgid32",
            "setresuid",
            "setresuid32",
            "setreuid",
            "setreuid32",
            "setrlimit",
            "setsid",
            "setsockopt",
            "settimeofday",
            "setuid",
            "setuid32",
            "setxattr",
            "setxattrat",
            "sgetmask",
            "shmat",
            "shmctl",
            "shmdt",
            "shmget",
            "shutdown",
            "sigaction",
            "sigaltstack",
            "signal",
            "signalfd",
            "signalfd4",
            "sigpending",
            "sigprocmask",
            "sigreturn",
            "sigsuspend",
            "socket",
            "socketcall",
            "socketpair",
            "splice",
            "spu_create",
            "spu_run",
            "ssetmask",
            "stat",
            "stat64",
            "statfs",
            "statfs64",
            "statmount",
            "statx",
            "stime",
            "subpage_prot",
            "swapcontext",
            "swapoff",
            "swapon",
            "switch_endian",
            "symlink",
            "symlinkat",
            "sync",
            "sync_file_range",
            "sync_file_range2",
            "syncfs",
            "sys_debug_setcontext",
            "syscall",
            "sysfs",
            "sysinfo",
            "syslog",
            "sysmips",
            "tee",
            "tgkill",
            "time",
            "timer_create",
            "timer_delete",
            "timer_getoverrun",
            "timer_gettime",
            "timer_gettime64",
            "timer_settime",
            "timer_settime64",
            "timerfd",
            "timerfd_create",
            "timerfd_gettime",
            "timerfd_gettime64",
            "timerfd_settime",
            "timerfd_settime64",
            "times",
            "tkill",
            "truncate",
            "truncate64",
            "ugetrlimit",
            "umask",
            "umount",
            "umount2",
            "uname",
            "unlink",
            "unlinkat",
            "unshare",
            "uprobe",
            "uretprobe",
            "userfaultfd",
            "usr26",
            "usr32",
            "ustat",
            "utime",
            "utimensat",
            "utimensat_time64",
            "utimes",
            "utrap_install",
            "vfork",
            "vhangup",
            "vm86",
            "vm86old",
            "vmsplice",
            "wait4",
            "waitid",
            "waitpid",
            "write",
            "writev",
        ],
    ),
];

/// Render one syscall filter set exactly like C's dump_syscall_filter: the set
/// name, its help comment, then each member (a syscall name or a nested "@set"
/// reference), all printed verbatim.
fn dump_syscall_filter_set(name: &str, comment: &str, members: &[&str]) {
    println!("{name}");
    println!("    # {comment}");
    for &m in members {
        println!("    {m}");
    }
}

fn cmd_syscall_filter(args: &[String]) {
    use std::collections::BTreeSet;

    if !args.is_empty() {
        for (i, name) in args.iter().enumerate() {
            if i > 0 {
                println!();
            }
            match SYSCALL_SETS.iter().find(|(n, _, _)| *n == name.as_str()) {
                Some(&(n, c, m)) => dump_syscall_filter_set(n, c, m),
                None => {
                    eprintln!("Filter set \"{name}\" not found.");
                    std::process::exit(1);
                }
            }
        }
        return;
    }

    // Full listing: every set, then the ungrouped and unlisted sections. C's
    // syscall_set_add/remove operate on DIRECT syscall members only (nested "@"
    // references are skipped, not expanded).
    for (i, &(n, c, m)) in SYSCALL_SETS.iter().enumerate() {
        if i > 0 {
            println!();
        }
        dump_syscall_filter_set(n, c, m);
    }

    let direct = |m: &'static [&'static str]| m.iter().copied().filter(|s| !s.starts_with('@'));
    let known = SYSCALL_SETS.last().map(|(_, _, m)| *m).unwrap_or(&[]);
    let grouped: BTreeSet<&str> = SYSCALL_SETS[..SYSCALL_SETS.len().saturating_sub(1)]
        .iter()
        .flat_map(|(_, _, m)| direct(m))
        .collect();
    let mut ungrouped: Vec<&str> = direct(known).filter(|s| !grouped.contains(s)).collect();
    ungrouped.sort_unstable();
    println!();
    println!(
        "# Ungrouped System Calls (known but not included in any of the groups except @known):"
    );
    for s in ungrouped {
        println!("#   {s}");
    }

    syscall_filter_unlisted();
}

/// C's load_kernel_syscalls reads the tracefs available_events list; the
/// "Unlisted" section is the syscalls it knows that are in no group. When the
/// file can't be read, C prints a blank line then a notice to stderr.
fn syscall_filter_unlisted() {
    use std::collections::BTreeSet;

    let read = std::fs::read_to_string("/sys/kernel/tracing/available_events")
        .or_else(|_| std::fs::read_to_string("/sys/kernel/debug/tracing/available_events"));
    match read {
        Err(e) => {
            println!();
            let msg = match e.raw_os_error() {
                Some(errno) => unsafe {
                    std::ffi::CStr::from_ptr(libc::strerror(errno))
                        .to_string_lossy()
                        .into_owned()
                },
                None => e.to_string(),
            };
            eprintln!(
                "# Not showing unlisted system calls, couldn't retrieve kernel system call list: {msg}"
            );
        }
        Ok(content) => {
            let grouped: BTreeSet<&str> = SYSCALL_SETS
                .iter()
                .flat_map(|(_, _, m)| m.iter().copied().filter(|s| !s.starts_with('@')))
                .collect();
            // Some syscalls are named differently inside the kernel; C hides these.
            let hidden = ["newuname", "newfstat", "newstat", "newlstat", "sysctl"];
            let mut unlisted: Vec<String> = content
                .lines()
                .filter_map(|l| l.strip_prefix("syscalls:sys_enter_"))
                .filter(|e| !hidden.contains(e) && !grouped.contains(*e))
                .map(String::from)
                .collect();
            unlisted.sort();
            unlisted.dedup();
            if !unlisted.is_empty() {
                println!();
                println!(
                    "# Unlisted System Calls (supported by the local kernel, but not included in any of the groups listed above):"
                );
                for s in unlisted {
                    println!("#   {s}");
                }
            }
        }
    }
}

// ── Transient (D-Bus-settable) unit properties ─────────────────────────────

// GENERATED from `systemd-analyze transient-settings <type>` (systemd 260.2).
// Do not hand-edit; the differential oracle validates it against C. The order
// mirrors C's bus_dump_transient_settings property tables.
const TRANSIENT_SETTINGS: &[(&str, &[&str])] = &[
    (
        "service",
        &[
            "DevicePolicy",
            "Slice",
            "ManagedOOMSwap",
            "ManagedOOMMemoryPressure",
            "ManagedOOMPreference",
            "MemoryPressureWatch",
            "DelegateSubgroup",
            "ManagedOOMMemoryPressureLimit",
            "MemoryAccounting",
            "MemoryZSwapWriteback",
            "IOAccounting",
            "TasksAccounting",
            "IPAccounting",
            "CoredumpReceive",
            "CPUWeight",
            "StartupCPUWeight",
            "IOWeight",
            "StartupIOWeight",
            "AllowedCPUs",
            "StartupAllowedCPUs",
            "AllowedMemoryNodes",
            "StartupAllowedMemoryNodes",
            "DisableControllers",
            "Delegate",
            "MemoryMin",
            "MemoryLow",
            "MemoryHigh",
            "MemoryMax",
            "MemorySwapMax",
            "MemoryZSwapMax",
            "TasksMax",
            "CPUQuota",
            "CPUQuotaPeriodSec",
            "DeviceAllow",
            "IODeviceWeight",
            "IODeviceLatencyTargetSec",
            "IPAddressAllow",
            "IPAddressDeny",
            "IPIngressFilterPath",
            "IPEgressFilterPath",
            "BPFProgram",
            "SocketBindAllow",
            "SocketBindDeny",
            "MemoryPressureThresholdSec",
            "NFTSet",
            "BindNetworkInterface",
            "ManagedOOMMemoryPressureDurationSec",
            "IOReadBandwidthMax",
            "IOWriteBandwidthMax",
            "IOReadIOPSMax",
            "IOWriteIOPSMax",
            "User",
            "Group",
            "UtmpIdentifier",
            "UtmpMode",
            "PAMName",
            "TTYPath",
            "WorkingDirectory",
            "RootDirectory",
            "SyslogIdentifier",
            "ProtectSystem",
            "ProtectHome",
            "SELinuxContext",
            "RootImage",
            "RootVerity",
            "RootMStack",
            "RuntimeDirectoryPreserve",
            "Personality",
            "KeyringMode",
            "ProtectProc",
            "ProcSubset",
            "NetworkNamespacePath",
            "UserNamespacePath",
            "IPCNamespacePath",
            "LogNamespace",
            "RootImagePolicy",
            "MountImagePolicy",
            "ExtensionImagePolicy",
            "PrivatePIDs",
            "PrivateBPF",
            "BPFDelegateCommands",
            "BPFDelegateMaps",
            "BPFDelegatePrograms",
            "BPFDelegateAttachments",
            "IgnoreSIGPIPE",
            "TTYVHangup",
            "TTYReset",
            "TTYVTDisallocate",
            "PrivateDevices",
            "PrivateNetwork",
            "PrivateMounts",
            "PrivateIPC",
            "NoNewPrivileges",
            "SyslogLevelPrefix",
            "MemoryDenyWriteExecute",
            "RestrictRealtime",
            "DynamicUser",
            "RemoveIPC",
            "ProtectKernelTunables",
            "ProtectKernelModules",
            "ProtectKernelLogs",
            "ProtectClock",
            "MountAPIVFS",
            "BindLogSockets",
            "CPUSchedulingResetOnFork",
            "LockPersonality",
            "MemoryKSM",
            "MemoryTHP",
            "RestrictSUIDSGID",
            "RootEphemeral",
            "SetLoginEnvironment",
            "ReadWriteDirectories",
            "ReadOnlyDirectories",
            "InaccessibleDirectories",
            "ReadWritePaths",
            "ReadOnlyPaths",
            "InaccessiblePaths",
            "ExecPaths",
            "NoExecPaths",
            "ExecSearchPath",
            "ExtensionDirectories",
            "ConfigurationDirectory",
            "SupplementaryGroups",
            "SystemCallArchitectures",
            "SyslogLevel",
            "LogLevelMax",
            "SyslogFacility",
            "SecureBits",
            "CPUSchedulingPolicy",
            "CPUSchedulingPriority",
            "OOMScoreAdjust",
            "CoredumpFilter",
            "Nice",
            "SystemCallErrorNumber",
            "IOSchedulingClass",
            "IOSchedulingPriority",
            "RuntimeDirectoryMode",
            "StateDirectoryMode",
            "CacheDirectoryMode",
            "LogsDirectoryMode",
            "ConfigurationDirectoryMode",
            "UMask",
            "TimerSlackNSec",
            "LogRateLimitIntervalSec",
            "LogRateLimitBurst",
            "TTYRows",
            "TTYColumns",
            "MountFlags",
            "Environment",
            "UnsetEnvironment",
            "PassEnvironment",
            "EnvironmentFile",
            "SetCredential",
            "SetCredentialEncrypted",
            "LoadCredential",
            "LoadCredentialEncrypted",
            "ImportCredential",
            "LogExtraFields",
            "LogFilterPatterns",
            "StandardInput",
            "StandardOutput",
            "StandardError",
            "StandardInputText",
            "StandardInputData",
            "AppArmorProfile",
            "SmackProcessLabel",
            "CapabilityBoundingSet",
            "AmbientCapabilities",
            "CPUAffinity",
            "NUMAPolicy",
            "NUMAMask",
            "RestrictAddressFamilies",
            "RestrictFileSystems",
            "SystemCallFilter",
            "SystemCallLog",
            "RestrictNetworkInterfaces",
            "RestrictNamespaces",
            "DelegateNamespaces",
            "BindPaths",
            "BindReadOnlyPaths",
            "TemporaryFileSystem",
            "RootHash",
            "RootHashSignature",
            "RootImageOptions",
            "MountImages",
            "ExtensionImages",
            "StateDirectory",
            "RuntimeDirectory",
            "CacheDirectory",
            "LogsDirectory",
            "ProtectHostname",
            "PrivateTmp",
            "ProtectControlGroups",
            "PrivateUsers",
            "StateDirectoryQuota",
            "CacheDirectoryQuota",
            "LogsDirectoryQuota",
            "StateDirectoryAccounting",
            "CacheDirectoryAccounting",
            "LogsDirectoryAccounting",
            "LimitCPU",
            "LimitFSIZE",
            "LimitDATA",
            "LimitSTACK",
            "LimitCORE",
            "LimitRSS",
            "LimitNPROC",
            "LimitNOFILE",
            "LimitMEMLOCK",
            "LimitAS",
            "LimitLOCKS",
            "LimitSIGPENDING",
            "LimitMSGQUEUE",
            "LimitNICE",
            "LimitRTPRIO",
            "LimitRTTIME",
            "KillMode",
            "SendSIGHUP",
            "SendSIGKILL",
            "KillSignal",
            "RestartKillSignal",
            "FinalKillSignal",
            "WatchdogSignal",
            "PIDFile",
            "Type",
            "ExitType",
            "Restart",
            "RestartMode",
            "BusName",
            "NotifyAccess",
            "USBFunctionDescriptors",
            "USBFunctionStrings",
            "OOMPolicy",
            "TimeoutStartFailureMode",
            "TimeoutStopFailureMode",
            "FileDescriptorStorePreserve",
            "PermissionsStartOnly",
            "RootDirectoryStartOnly",
            "RemainAfterExit",
            "GuessMainPID",
            "RestartSec",
            "RestartMaxDelaySec",
            "RestartRandomizedDelaySec",
            "TimeoutStartSec",
            "TimeoutStopSec",
            "TimeoutAbortSec",
            "RuntimeMaxSec",
            "RuntimeRandomizedExtraSec",
            "WatchdogSec",
            "TimeoutSec",
            "FileDescriptorStoreMax",
            "RestartSteps",
            "ExecCondition",
            "ExecStartPre",
            "ExecStart",
            "ExecStartPost",
            "ExecReload",
            "ExecReloadPost",
            "ExecStop",
            "ExecStopPost",
            "RestartPreventExitStatus",
            "RestartForceExitStatus",
            "SuccessExitStatus",
            "OpenFile",
            "ReloadSignal",
            "RefreshOnReload",
            "Description",
            "SourcePath",
            "OnFailureJobMode",
            "JobTimeoutAction",
            "JobTimeoutRebootArgument",
            "StartLimitAction",
            "FailureAction",
            "SuccessAction",
            "RebootArgument",
            "CollectMode",
            "StopWhenUnneeded",
            "RefuseManualStart",
            "RefuseManualStop",
            "AllowIsolate",
            "IgnoreOnIsolate",
            "SurviveFinalKillSignal",
            "DefaultDependencies",
            "JobTimeoutSec",
            "JobRunningTimeoutSec",
            "StartLimitIntervalSec",
            "StartLimitBurst",
            "SuccessActionExitStatus",
            "FailureActionExitStatus",
            "Documentation",
            "RequiresMountsFor",
            "WantsMountsFor",
            "Markers",
            "Requires",
            "Requisite",
            "Wants",
            "BindsTo",
            "PartOf",
            "Upholds",
            "RequiredBy",
            "RequisiteOf",
            "WantedBy",
            "BoundBy",
            "ConsistsOf",
            "UpheldBy",
            "Conflicts",
            "ConflictedBy",
            "Before",
            "After",
            "OnSuccess",
            "OnSuccessOf",
            "OnFailure",
            "OnFailureOf",
            "Triggers",
            "TriggeredBy",
            "PropagatesReloadTo",
            "ReloadPropagatedFrom",
            "PropagatesStopTo",
            "StopPropagatedFrom",
            "JoinsNamespaceOf",
            "References",
            "ReferencedBy",
            "InSlice",
            "SliceOf",
            "ConditionArchitecture",
            "ConditionFirmware",
            "ConditionVirtualization",
            "ConditionHost",
            "ConditionKernelCommandLine",
            "ConditionVersion",
            "ConditionCredential",
            "ConditionSecurity",
            "ConditionCapability",
            "ConditionACPower",
            "ConditionMemory",
            "ConditionCPUs",
            "ConditionEnvironment",
            "ConditionCPUFeature",
            "ConditionOSRelease",
            "ConditionMemoryPressure",
            "ConditionCPUPressure",
            "ConditionIOPressure",
            "ConditionNeedsUpdate",
            "ConditionFirstBoot",
            "ConditionPathExists",
            "ConditionPathExistsGlob",
            "ConditionPathIsDirectory",
            "ConditionPathIsSymbolicLink",
            "ConditionPathIsMountPoint",
            "ConditionPathIsReadWrite",
            "ConditionPathIsEncrypted",
            "ConditionPathIsSocket",
            "ConditionDirectoryNotEmpty",
            "ConditionFileNotEmpty",
            "ConditionFileIsExecutable",
            "ConditionUser",
            "ConditionGroup",
            "ConditionControlGroupController",
            "ConditionKernelModuleLoaded",
            "AssertArchitecture",
            "AssertFirmware",
            "AssertVirtualization",
            "AssertHost",
            "AssertKernelCommandLine",
            "AssertVersion",
            "AssertCredential",
            "AssertSecurity",
            "AssertCapability",
            "AssertACPower",
            "AssertMemory",
            "AssertCPUs",
            "AssertEnvironment",
            "AssertCPUFeature",
            "AssertOSRelease",
            "AssertMemoryPressure",
            "AssertCPUPressure",
            "AssertIOPressure",
            "AssertNeedsUpdate",
            "AssertFirstBoot",
            "AssertPathExists",
            "AssertPathExistsGlob",
            "AssertPathIsDirectory",
            "AssertPathIsSymbolicLink",
            "AssertPathIsMountPoint",
            "AssertPathIsReadWrite",
            "AssertPathIsEncrypted",
            "AssertPathIsSocket",
            "AssertDirectoryNotEmpty",
            "AssertFileNotEmpty",
            "AssertFileIsExecutable",
            "AssertUser",
            "AssertGroup",
            "AssertControlGroupController",
            "AssertKernelModuleLoaded",
        ],
    ),
    (
        "socket",
        &[
            "DevicePolicy",
            "Slice",
            "ManagedOOMSwap",
            "ManagedOOMMemoryPressure",
            "ManagedOOMPreference",
            "MemoryPressureWatch",
            "DelegateSubgroup",
            "ManagedOOMMemoryPressureLimit",
            "MemoryAccounting",
            "MemoryZSwapWriteback",
            "IOAccounting",
            "TasksAccounting",
            "IPAccounting",
            "CoredumpReceive",
            "CPUWeight",
            "StartupCPUWeight",
            "IOWeight",
            "StartupIOWeight",
            "AllowedCPUs",
            "StartupAllowedCPUs",
            "AllowedMemoryNodes",
            "StartupAllowedMemoryNodes",
            "DisableControllers",
            "Delegate",
            "MemoryMin",
            "MemoryLow",
            "MemoryHigh",
            "MemoryMax",
            "MemorySwapMax",
            "MemoryZSwapMax",
            "TasksMax",
            "CPUQuota",
            "CPUQuotaPeriodSec",
            "DeviceAllow",
            "IODeviceWeight",
            "IODeviceLatencyTargetSec",
            "IPAddressAllow",
            "IPAddressDeny",
            "IPIngressFilterPath",
            "IPEgressFilterPath",
            "BPFProgram",
            "SocketBindAllow",
            "SocketBindDeny",
            "MemoryPressureThresholdSec",
            "NFTSet",
            "BindNetworkInterface",
            "ManagedOOMMemoryPressureDurationSec",
            "IOReadBandwidthMax",
            "IOWriteBandwidthMax",
            "IOReadIOPSMax",
            "IOWriteIOPSMax",
            "User",
            "Group",
            "UtmpIdentifier",
            "UtmpMode",
            "PAMName",
            "TTYPath",
            "WorkingDirectory",
            "RootDirectory",
            "SyslogIdentifier",
            "ProtectSystem",
            "ProtectHome",
            "SELinuxContext",
            "RootImage",
            "RootVerity",
            "RootMStack",
            "RuntimeDirectoryPreserve",
            "Personality",
            "KeyringMode",
            "ProtectProc",
            "ProcSubset",
            "NetworkNamespacePath",
            "UserNamespacePath",
            "IPCNamespacePath",
            "LogNamespace",
            "RootImagePolicy",
            "MountImagePolicy",
            "ExtensionImagePolicy",
            "PrivatePIDs",
            "PrivateBPF",
            "BPFDelegateCommands",
            "BPFDelegateMaps",
            "BPFDelegatePrograms",
            "BPFDelegateAttachments",
            "IgnoreSIGPIPE",
            "TTYVHangup",
            "TTYReset",
            "TTYVTDisallocate",
            "PrivateDevices",
            "PrivateNetwork",
            "PrivateMounts",
            "PrivateIPC",
            "NoNewPrivileges",
            "SyslogLevelPrefix",
            "MemoryDenyWriteExecute",
            "RestrictRealtime",
            "DynamicUser",
            "RemoveIPC",
            "ProtectKernelTunables",
            "ProtectKernelModules",
            "ProtectKernelLogs",
            "ProtectClock",
            "MountAPIVFS",
            "BindLogSockets",
            "CPUSchedulingResetOnFork",
            "LockPersonality",
            "MemoryKSM",
            "MemoryTHP",
            "RestrictSUIDSGID",
            "RootEphemeral",
            "SetLoginEnvironment",
            "ReadWriteDirectories",
            "ReadOnlyDirectories",
            "InaccessibleDirectories",
            "ReadWritePaths",
            "ReadOnlyPaths",
            "InaccessiblePaths",
            "ExecPaths",
            "NoExecPaths",
            "ExecSearchPath",
            "ExtensionDirectories",
            "ConfigurationDirectory",
            "SupplementaryGroups",
            "SystemCallArchitectures",
            "SyslogLevel",
            "LogLevelMax",
            "SyslogFacility",
            "SecureBits",
            "CPUSchedulingPolicy",
            "CPUSchedulingPriority",
            "OOMScoreAdjust",
            "CoredumpFilter",
            "Nice",
            "SystemCallErrorNumber",
            "IOSchedulingClass",
            "IOSchedulingPriority",
            "RuntimeDirectoryMode",
            "StateDirectoryMode",
            "CacheDirectoryMode",
            "LogsDirectoryMode",
            "ConfigurationDirectoryMode",
            "UMask",
            "TimerSlackNSec",
            "LogRateLimitIntervalSec",
            "LogRateLimitBurst",
            "TTYRows",
            "TTYColumns",
            "MountFlags",
            "Environment",
            "UnsetEnvironment",
            "PassEnvironment",
            "EnvironmentFile",
            "SetCredential",
            "SetCredentialEncrypted",
            "LoadCredential",
            "LoadCredentialEncrypted",
            "ImportCredential",
            "LogExtraFields",
            "LogFilterPatterns",
            "StandardInput",
            "StandardOutput",
            "StandardError",
            "StandardInputText",
            "StandardInputData",
            "AppArmorProfile",
            "SmackProcessLabel",
            "CapabilityBoundingSet",
            "AmbientCapabilities",
            "CPUAffinity",
            "NUMAPolicy",
            "NUMAMask",
            "RestrictAddressFamilies",
            "RestrictFileSystems",
            "SystemCallFilter",
            "SystemCallLog",
            "RestrictNetworkInterfaces",
            "RestrictNamespaces",
            "DelegateNamespaces",
            "BindPaths",
            "BindReadOnlyPaths",
            "TemporaryFileSystem",
            "RootHash",
            "RootHashSignature",
            "RootImageOptions",
            "MountImages",
            "ExtensionImages",
            "StateDirectory",
            "RuntimeDirectory",
            "CacheDirectory",
            "LogsDirectory",
            "ProtectHostname",
            "PrivateTmp",
            "ProtectControlGroups",
            "PrivateUsers",
            "StateDirectoryQuota",
            "CacheDirectoryQuota",
            "LogsDirectoryQuota",
            "StateDirectoryAccounting",
            "CacheDirectoryAccounting",
            "LogsDirectoryAccounting",
            "LimitCPU",
            "LimitFSIZE",
            "LimitDATA",
            "LimitSTACK",
            "LimitCORE",
            "LimitRSS",
            "LimitNPROC",
            "LimitNOFILE",
            "LimitMEMLOCK",
            "LimitAS",
            "LimitLOCKS",
            "LimitSIGPENDING",
            "LimitMSGQUEUE",
            "LimitNICE",
            "LimitRTPRIO",
            "LimitRTTIME",
            "KillMode",
            "SendSIGHUP",
            "SendSIGKILL",
            "KillSignal",
            "RestartKillSignal",
            "FinalKillSignal",
            "WatchdogSignal",
            "Accept",
            "FlushPending",
            "Writable",
            "KeepAlive",
            "NoDelay",
            "FreeBind",
            "Transparent",
            "Broadcast",
            "PassCredentials",
            "PassFileDescriptorsToExec",
            "PassSecurity",
            "PassPacketInfo",
            "ReusePort",
            "RemoveOnStop",
            "SELinuxContextFromNet",
            "Priority",
            "IPTTL",
            "Mark",
            "IPTOS",
            "Backlog",
            "MaxConnections",
            "MaxConnectionsPerSource",
            "KeepAliveProbes",
            "TriggerLimitBurst",
            "PollLimitBurst",
            "SocketMode",
            "DirectoryMode",
            "MessageQueueMaxMessages",
            "MessageQueueMessageSize",
            "TimeoutSec",
            "KeepAliveTimeSec",
            "KeepAliveIntervalSec",
            "DeferAcceptSec",
            "TriggerLimitIntervalSec",
            "PollLimitIntervalSec",
            "DeferTriggerMaxSec",
            "ReceiveBuffer",
            "SendBuffer",
            "PipeSize",
            "ExecStartPre",
            "ExecStartPost",
            "ExecReload",
            "ExecStopPost",
            "SmackLabel",
            "SmackLabelIPIn",
            "SmackLabelIPOut",
            "TCPCongestion",
            "BindToDevice",
            "BindIPv6Only",
            "FileDescriptorName",
            "SocketUser",
            "SocketGroup",
            "Timestamping",
            "DeferTrigger",
            "Symlinks",
            "SocketProtocol",
            "ListenStream",
            "ListenDatagram",
            "ListenSequentialPacket",
            "ListenNetlink",
            "ListenSpecial",
            "ListenMessageQueue",
            "ListenFIFO",
            "ListenUSBFunction",
            "Description",
            "SourcePath",
            "OnFailureJobMode",
            "JobTimeoutAction",
            "JobTimeoutRebootArgument",
            "StartLimitAction",
            "FailureAction",
            "SuccessAction",
            "RebootArgument",
            "CollectMode",
            "StopWhenUnneeded",
            "RefuseManualStart",
            "RefuseManualStop",
            "AllowIsolate",
            "IgnoreOnIsolate",
            "SurviveFinalKillSignal",
            "DefaultDependencies",
            "JobTimeoutSec",
            "JobRunningTimeoutSec",
            "StartLimitIntervalSec",
            "StartLimitBurst",
            "SuccessActionExitStatus",
            "FailureActionExitStatus",
            "Documentation",
            "RequiresMountsFor",
            "WantsMountsFor",
            "Markers",
            "Requires",
            "Requisite",
            "Wants",
            "BindsTo",
            "PartOf",
            "Upholds",
            "RequiredBy",
            "RequisiteOf",
            "WantedBy",
            "BoundBy",
            "ConsistsOf",
            "UpheldBy",
            "Conflicts",
            "ConflictedBy",
            "Before",
            "After",
            "OnSuccess",
            "OnSuccessOf",
            "OnFailure",
            "OnFailureOf",
            "Triggers",
            "TriggeredBy",
            "PropagatesReloadTo",
            "ReloadPropagatedFrom",
            "PropagatesStopTo",
            "StopPropagatedFrom",
            "JoinsNamespaceOf",
            "References",
            "ReferencedBy",
            "InSlice",
            "SliceOf",
            "ConditionArchitecture",
            "ConditionFirmware",
            "ConditionVirtualization",
            "ConditionHost",
            "ConditionKernelCommandLine",
            "ConditionVersion",
            "ConditionCredential",
            "ConditionSecurity",
            "ConditionCapability",
            "ConditionACPower",
            "ConditionMemory",
            "ConditionCPUs",
            "ConditionEnvironment",
            "ConditionCPUFeature",
            "ConditionOSRelease",
            "ConditionMemoryPressure",
            "ConditionCPUPressure",
            "ConditionIOPressure",
            "ConditionNeedsUpdate",
            "ConditionFirstBoot",
            "ConditionPathExists",
            "ConditionPathExistsGlob",
            "ConditionPathIsDirectory",
            "ConditionPathIsSymbolicLink",
            "ConditionPathIsMountPoint",
            "ConditionPathIsReadWrite",
            "ConditionPathIsEncrypted",
            "ConditionPathIsSocket",
            "ConditionDirectoryNotEmpty",
            "ConditionFileNotEmpty",
            "ConditionFileIsExecutable",
            "ConditionUser",
            "ConditionGroup",
            "ConditionControlGroupController",
            "ConditionKernelModuleLoaded",
            "AssertArchitecture",
            "AssertFirmware",
            "AssertVirtualization",
            "AssertHost",
            "AssertKernelCommandLine",
            "AssertVersion",
            "AssertCredential",
            "AssertSecurity",
            "AssertCapability",
            "AssertACPower",
            "AssertMemory",
            "AssertCPUs",
            "AssertEnvironment",
            "AssertCPUFeature",
            "AssertOSRelease",
            "AssertMemoryPressure",
            "AssertCPUPressure",
            "AssertIOPressure",
            "AssertNeedsUpdate",
            "AssertFirstBoot",
            "AssertPathExists",
            "AssertPathExistsGlob",
            "AssertPathIsDirectory",
            "AssertPathIsSymbolicLink",
            "AssertPathIsMountPoint",
            "AssertPathIsReadWrite",
            "AssertPathIsEncrypted",
            "AssertPathIsSocket",
            "AssertDirectoryNotEmpty",
            "AssertFileNotEmpty",
            "AssertFileIsExecutable",
            "AssertUser",
            "AssertGroup",
            "AssertControlGroupController",
            "AssertKernelModuleLoaded",
        ],
    ),
    (
        "target",
        &[
            "Description",
            "SourcePath",
            "OnFailureJobMode",
            "JobTimeoutAction",
            "JobTimeoutRebootArgument",
            "StartLimitAction",
            "FailureAction",
            "SuccessAction",
            "RebootArgument",
            "CollectMode",
            "StopWhenUnneeded",
            "RefuseManualStart",
            "RefuseManualStop",
            "AllowIsolate",
            "IgnoreOnIsolate",
            "SurviveFinalKillSignal",
            "DefaultDependencies",
            "JobTimeoutSec",
            "JobRunningTimeoutSec",
            "StartLimitIntervalSec",
            "StartLimitBurst",
            "SuccessActionExitStatus",
            "FailureActionExitStatus",
            "Documentation",
            "RequiresMountsFor",
            "WantsMountsFor",
            "Markers",
            "Requires",
            "Requisite",
            "Wants",
            "BindsTo",
            "PartOf",
            "Upholds",
            "RequiredBy",
            "RequisiteOf",
            "WantedBy",
            "BoundBy",
            "ConsistsOf",
            "UpheldBy",
            "Conflicts",
            "ConflictedBy",
            "Before",
            "After",
            "OnSuccess",
            "OnSuccessOf",
            "OnFailure",
            "OnFailureOf",
            "Triggers",
            "TriggeredBy",
            "PropagatesReloadTo",
            "ReloadPropagatedFrom",
            "PropagatesStopTo",
            "StopPropagatedFrom",
            "JoinsNamespaceOf",
            "References",
            "ReferencedBy",
            "InSlice",
            "SliceOf",
            "ConditionArchitecture",
            "ConditionFirmware",
            "ConditionVirtualization",
            "ConditionHost",
            "ConditionKernelCommandLine",
            "ConditionVersion",
            "ConditionCredential",
            "ConditionSecurity",
            "ConditionCapability",
            "ConditionACPower",
            "ConditionMemory",
            "ConditionCPUs",
            "ConditionEnvironment",
            "ConditionCPUFeature",
            "ConditionOSRelease",
            "ConditionMemoryPressure",
            "ConditionCPUPressure",
            "ConditionIOPressure",
            "ConditionNeedsUpdate",
            "ConditionFirstBoot",
            "ConditionPathExists",
            "ConditionPathExistsGlob",
            "ConditionPathIsDirectory",
            "ConditionPathIsSymbolicLink",
            "ConditionPathIsMountPoint",
            "ConditionPathIsReadWrite",
            "ConditionPathIsEncrypted",
            "ConditionPathIsSocket",
            "ConditionDirectoryNotEmpty",
            "ConditionFileNotEmpty",
            "ConditionFileIsExecutable",
            "ConditionUser",
            "ConditionGroup",
            "ConditionControlGroupController",
            "ConditionKernelModuleLoaded",
            "AssertArchitecture",
            "AssertFirmware",
            "AssertVirtualization",
            "AssertHost",
            "AssertKernelCommandLine",
            "AssertVersion",
            "AssertCredential",
            "AssertSecurity",
            "AssertCapability",
            "AssertACPower",
            "AssertMemory",
            "AssertCPUs",
            "AssertEnvironment",
            "AssertCPUFeature",
            "AssertOSRelease",
            "AssertMemoryPressure",
            "AssertCPUPressure",
            "AssertIOPressure",
            "AssertNeedsUpdate",
            "AssertFirstBoot",
            "AssertPathExists",
            "AssertPathExistsGlob",
            "AssertPathIsDirectory",
            "AssertPathIsSymbolicLink",
            "AssertPathIsMountPoint",
            "AssertPathIsReadWrite",
            "AssertPathIsEncrypted",
            "AssertPathIsSocket",
            "AssertDirectoryNotEmpty",
            "AssertFileNotEmpty",
            "AssertFileIsExecutable",
            "AssertUser",
            "AssertGroup",
            "AssertControlGroupController",
            "AssertKernelModuleLoaded",
        ],
    ),
    (
        "device",
        &[
            "Description",
            "SourcePath",
            "OnFailureJobMode",
            "JobTimeoutAction",
            "JobTimeoutRebootArgument",
            "StartLimitAction",
            "FailureAction",
            "SuccessAction",
            "RebootArgument",
            "CollectMode",
            "StopWhenUnneeded",
            "RefuseManualStart",
            "RefuseManualStop",
            "AllowIsolate",
            "IgnoreOnIsolate",
            "SurviveFinalKillSignal",
            "DefaultDependencies",
            "JobTimeoutSec",
            "JobRunningTimeoutSec",
            "StartLimitIntervalSec",
            "StartLimitBurst",
            "SuccessActionExitStatus",
            "FailureActionExitStatus",
            "Documentation",
            "RequiresMountsFor",
            "WantsMountsFor",
            "Markers",
            "Requires",
            "Requisite",
            "Wants",
            "BindsTo",
            "PartOf",
            "Upholds",
            "RequiredBy",
            "RequisiteOf",
            "WantedBy",
            "BoundBy",
            "ConsistsOf",
            "UpheldBy",
            "Conflicts",
            "ConflictedBy",
            "Before",
            "After",
            "OnSuccess",
            "OnSuccessOf",
            "OnFailure",
            "OnFailureOf",
            "Triggers",
            "TriggeredBy",
            "PropagatesReloadTo",
            "ReloadPropagatedFrom",
            "PropagatesStopTo",
            "StopPropagatedFrom",
            "JoinsNamespaceOf",
            "References",
            "ReferencedBy",
            "InSlice",
            "SliceOf",
            "ConditionArchitecture",
            "ConditionFirmware",
            "ConditionVirtualization",
            "ConditionHost",
            "ConditionKernelCommandLine",
            "ConditionVersion",
            "ConditionCredential",
            "ConditionSecurity",
            "ConditionCapability",
            "ConditionACPower",
            "ConditionMemory",
            "ConditionCPUs",
            "ConditionEnvironment",
            "ConditionCPUFeature",
            "ConditionOSRelease",
            "ConditionMemoryPressure",
            "ConditionCPUPressure",
            "ConditionIOPressure",
            "ConditionNeedsUpdate",
            "ConditionFirstBoot",
            "ConditionPathExists",
            "ConditionPathExistsGlob",
            "ConditionPathIsDirectory",
            "ConditionPathIsSymbolicLink",
            "ConditionPathIsMountPoint",
            "ConditionPathIsReadWrite",
            "ConditionPathIsEncrypted",
            "ConditionPathIsSocket",
            "ConditionDirectoryNotEmpty",
            "ConditionFileNotEmpty",
            "ConditionFileIsExecutable",
            "ConditionUser",
            "ConditionGroup",
            "ConditionControlGroupController",
            "ConditionKernelModuleLoaded",
            "AssertArchitecture",
            "AssertFirmware",
            "AssertVirtualization",
            "AssertHost",
            "AssertKernelCommandLine",
            "AssertVersion",
            "AssertCredential",
            "AssertSecurity",
            "AssertCapability",
            "AssertACPower",
            "AssertMemory",
            "AssertCPUs",
            "AssertEnvironment",
            "AssertCPUFeature",
            "AssertOSRelease",
            "AssertMemoryPressure",
            "AssertCPUPressure",
            "AssertIOPressure",
            "AssertNeedsUpdate",
            "AssertFirstBoot",
            "AssertPathExists",
            "AssertPathExistsGlob",
            "AssertPathIsDirectory",
            "AssertPathIsSymbolicLink",
            "AssertPathIsMountPoint",
            "AssertPathIsReadWrite",
            "AssertPathIsEncrypted",
            "AssertPathIsSocket",
            "AssertDirectoryNotEmpty",
            "AssertFileNotEmpty",
            "AssertFileIsExecutable",
            "AssertUser",
            "AssertGroup",
            "AssertControlGroupController",
            "AssertKernelModuleLoaded",
        ],
    ),
    (
        "mount",
        &[
            "DevicePolicy",
            "Slice",
            "ManagedOOMSwap",
            "ManagedOOMMemoryPressure",
            "ManagedOOMPreference",
            "MemoryPressureWatch",
            "DelegateSubgroup",
            "ManagedOOMMemoryPressureLimit",
            "MemoryAccounting",
            "MemoryZSwapWriteback",
            "IOAccounting",
            "TasksAccounting",
            "IPAccounting",
            "CoredumpReceive",
            "CPUWeight",
            "StartupCPUWeight",
            "IOWeight",
            "StartupIOWeight",
            "AllowedCPUs",
            "StartupAllowedCPUs",
            "AllowedMemoryNodes",
            "StartupAllowedMemoryNodes",
            "DisableControllers",
            "Delegate",
            "MemoryMin",
            "MemoryLow",
            "MemoryHigh",
            "MemoryMax",
            "MemorySwapMax",
            "MemoryZSwapMax",
            "TasksMax",
            "CPUQuota",
            "CPUQuotaPeriodSec",
            "DeviceAllow",
            "IODeviceWeight",
            "IODeviceLatencyTargetSec",
            "IPAddressAllow",
            "IPAddressDeny",
            "IPIngressFilterPath",
            "IPEgressFilterPath",
            "BPFProgram",
            "SocketBindAllow",
            "SocketBindDeny",
            "MemoryPressureThresholdSec",
            "NFTSet",
            "BindNetworkInterface",
            "ManagedOOMMemoryPressureDurationSec",
            "IOReadBandwidthMax",
            "IOWriteBandwidthMax",
            "IOReadIOPSMax",
            "IOWriteIOPSMax",
            "User",
            "Group",
            "UtmpIdentifier",
            "UtmpMode",
            "PAMName",
            "TTYPath",
            "WorkingDirectory",
            "RootDirectory",
            "SyslogIdentifier",
            "ProtectSystem",
            "ProtectHome",
            "SELinuxContext",
            "RootImage",
            "RootVerity",
            "RootMStack",
            "RuntimeDirectoryPreserve",
            "Personality",
            "KeyringMode",
            "ProtectProc",
            "ProcSubset",
            "NetworkNamespacePath",
            "UserNamespacePath",
            "IPCNamespacePath",
            "LogNamespace",
            "RootImagePolicy",
            "MountImagePolicy",
            "ExtensionImagePolicy",
            "PrivatePIDs",
            "PrivateBPF",
            "BPFDelegateCommands",
            "BPFDelegateMaps",
            "BPFDelegatePrograms",
            "BPFDelegateAttachments",
            "IgnoreSIGPIPE",
            "TTYVHangup",
            "TTYReset",
            "TTYVTDisallocate",
            "PrivateDevices",
            "PrivateNetwork",
            "PrivateMounts",
            "PrivateIPC",
            "NoNewPrivileges",
            "SyslogLevelPrefix",
            "MemoryDenyWriteExecute",
            "RestrictRealtime",
            "DynamicUser",
            "RemoveIPC",
            "ProtectKernelTunables",
            "ProtectKernelModules",
            "ProtectKernelLogs",
            "ProtectClock",
            "MountAPIVFS",
            "BindLogSockets",
            "CPUSchedulingResetOnFork",
            "LockPersonality",
            "MemoryKSM",
            "MemoryTHP",
            "RestrictSUIDSGID",
            "RootEphemeral",
            "SetLoginEnvironment",
            "ReadWriteDirectories",
            "ReadOnlyDirectories",
            "InaccessibleDirectories",
            "ReadWritePaths",
            "ReadOnlyPaths",
            "InaccessiblePaths",
            "ExecPaths",
            "NoExecPaths",
            "ExecSearchPath",
            "ExtensionDirectories",
            "ConfigurationDirectory",
            "SupplementaryGroups",
            "SystemCallArchitectures",
            "SyslogLevel",
            "LogLevelMax",
            "SyslogFacility",
            "SecureBits",
            "CPUSchedulingPolicy",
            "CPUSchedulingPriority",
            "OOMScoreAdjust",
            "CoredumpFilter",
            "Nice",
            "SystemCallErrorNumber",
            "IOSchedulingClass",
            "IOSchedulingPriority",
            "RuntimeDirectoryMode",
            "StateDirectoryMode",
            "CacheDirectoryMode",
            "LogsDirectoryMode",
            "ConfigurationDirectoryMode",
            "UMask",
            "TimerSlackNSec",
            "LogRateLimitIntervalSec",
            "LogRateLimitBurst",
            "TTYRows",
            "TTYColumns",
            "MountFlags",
            "Environment",
            "UnsetEnvironment",
            "PassEnvironment",
            "EnvironmentFile",
            "SetCredential",
            "SetCredentialEncrypted",
            "LoadCredential",
            "LoadCredentialEncrypted",
            "ImportCredential",
            "LogExtraFields",
            "LogFilterPatterns",
            "StandardInput",
            "StandardOutput",
            "StandardError",
            "StandardInputText",
            "StandardInputData",
            "AppArmorProfile",
            "SmackProcessLabel",
            "CapabilityBoundingSet",
            "AmbientCapabilities",
            "CPUAffinity",
            "NUMAPolicy",
            "NUMAMask",
            "RestrictAddressFamilies",
            "RestrictFileSystems",
            "SystemCallFilter",
            "SystemCallLog",
            "RestrictNetworkInterfaces",
            "RestrictNamespaces",
            "DelegateNamespaces",
            "BindPaths",
            "BindReadOnlyPaths",
            "TemporaryFileSystem",
            "RootHash",
            "RootHashSignature",
            "RootImageOptions",
            "MountImages",
            "ExtensionImages",
            "StateDirectory",
            "RuntimeDirectory",
            "CacheDirectory",
            "LogsDirectory",
            "ProtectHostname",
            "PrivateTmp",
            "ProtectControlGroups",
            "PrivateUsers",
            "StateDirectoryQuota",
            "CacheDirectoryQuota",
            "LogsDirectoryQuota",
            "StateDirectoryAccounting",
            "CacheDirectoryAccounting",
            "LogsDirectoryAccounting",
            "LimitCPU",
            "LimitFSIZE",
            "LimitDATA",
            "LimitSTACK",
            "LimitCORE",
            "LimitRSS",
            "LimitNPROC",
            "LimitNOFILE",
            "LimitMEMLOCK",
            "LimitAS",
            "LimitLOCKS",
            "LimitSIGPENDING",
            "LimitMSGQUEUE",
            "LimitNICE",
            "LimitRTPRIO",
            "LimitRTTIME",
            "KillMode",
            "SendSIGHUP",
            "SendSIGKILL",
            "KillSignal",
            "RestartKillSignal",
            "FinalKillSignal",
            "WatchdogSignal",
            "What",
            "Where",
            "Options",
            "Type",
            "TimeoutSec",
            "DirectoryMode",
            "SloppyOptions",
            "LazyUnmount",
            "ForceUnmount",
            "ReadwriteOnly",
            "Description",
            "SourcePath",
            "OnFailureJobMode",
            "JobTimeoutAction",
            "JobTimeoutRebootArgument",
            "StartLimitAction",
            "FailureAction",
            "SuccessAction",
            "RebootArgument",
            "CollectMode",
            "StopWhenUnneeded",
            "RefuseManualStart",
            "RefuseManualStop",
            "AllowIsolate",
            "IgnoreOnIsolate",
            "SurviveFinalKillSignal",
            "DefaultDependencies",
            "JobTimeoutSec",
            "JobRunningTimeoutSec",
            "StartLimitIntervalSec",
            "StartLimitBurst",
            "SuccessActionExitStatus",
            "FailureActionExitStatus",
            "Documentation",
            "RequiresMountsFor",
            "WantsMountsFor",
            "Markers",
            "Requires",
            "Requisite",
            "Wants",
            "BindsTo",
            "PartOf",
            "Upholds",
            "RequiredBy",
            "RequisiteOf",
            "WantedBy",
            "BoundBy",
            "ConsistsOf",
            "UpheldBy",
            "Conflicts",
            "ConflictedBy",
            "Before",
            "After",
            "OnSuccess",
            "OnSuccessOf",
            "OnFailure",
            "OnFailureOf",
            "Triggers",
            "TriggeredBy",
            "PropagatesReloadTo",
            "ReloadPropagatedFrom",
            "PropagatesStopTo",
            "StopPropagatedFrom",
            "JoinsNamespaceOf",
            "References",
            "ReferencedBy",
            "InSlice",
            "SliceOf",
            "ConditionArchitecture",
            "ConditionFirmware",
            "ConditionVirtualization",
            "ConditionHost",
            "ConditionKernelCommandLine",
            "ConditionVersion",
            "ConditionCredential",
            "ConditionSecurity",
            "ConditionCapability",
            "ConditionACPower",
            "ConditionMemory",
            "ConditionCPUs",
            "ConditionEnvironment",
            "ConditionCPUFeature",
            "ConditionOSRelease",
            "ConditionMemoryPressure",
            "ConditionCPUPressure",
            "ConditionIOPressure",
            "ConditionNeedsUpdate",
            "ConditionFirstBoot",
            "ConditionPathExists",
            "ConditionPathExistsGlob",
            "ConditionPathIsDirectory",
            "ConditionPathIsSymbolicLink",
            "ConditionPathIsMountPoint",
            "ConditionPathIsReadWrite",
            "ConditionPathIsEncrypted",
            "ConditionPathIsSocket",
            "ConditionDirectoryNotEmpty",
            "ConditionFileNotEmpty",
            "ConditionFileIsExecutable",
            "ConditionUser",
            "ConditionGroup",
            "ConditionControlGroupController",
            "ConditionKernelModuleLoaded",
            "AssertArchitecture",
            "AssertFirmware",
            "AssertVirtualization",
            "AssertHost",
            "AssertKernelCommandLine",
            "AssertVersion",
            "AssertCredential",
            "AssertSecurity",
            "AssertCapability",
            "AssertACPower",
            "AssertMemory",
            "AssertCPUs",
            "AssertEnvironment",
            "AssertCPUFeature",
            "AssertOSRelease",
            "AssertMemoryPressure",
            "AssertCPUPressure",
            "AssertIOPressure",
            "AssertNeedsUpdate",
            "AssertFirstBoot",
            "AssertPathExists",
            "AssertPathExistsGlob",
            "AssertPathIsDirectory",
            "AssertPathIsSymbolicLink",
            "AssertPathIsMountPoint",
            "AssertPathIsReadWrite",
            "AssertPathIsEncrypted",
            "AssertPathIsSocket",
            "AssertDirectoryNotEmpty",
            "AssertFileNotEmpty",
            "AssertFileIsExecutable",
            "AssertUser",
            "AssertGroup",
            "AssertControlGroupController",
            "AssertKernelModuleLoaded",
        ],
    ),
    (
        "automount",
        &[
            "Where",
            "ExtraOptions",
            "DirectoryMode",
            "TimeoutIdleSec",
            "Description",
            "SourcePath",
            "OnFailureJobMode",
            "JobTimeoutAction",
            "JobTimeoutRebootArgument",
            "StartLimitAction",
            "FailureAction",
            "SuccessAction",
            "RebootArgument",
            "CollectMode",
            "StopWhenUnneeded",
            "RefuseManualStart",
            "RefuseManualStop",
            "AllowIsolate",
            "IgnoreOnIsolate",
            "SurviveFinalKillSignal",
            "DefaultDependencies",
            "JobTimeoutSec",
            "JobRunningTimeoutSec",
            "StartLimitIntervalSec",
            "StartLimitBurst",
            "SuccessActionExitStatus",
            "FailureActionExitStatus",
            "Documentation",
            "RequiresMountsFor",
            "WantsMountsFor",
            "Markers",
            "Requires",
            "Requisite",
            "Wants",
            "BindsTo",
            "PartOf",
            "Upholds",
            "RequiredBy",
            "RequisiteOf",
            "WantedBy",
            "BoundBy",
            "ConsistsOf",
            "UpheldBy",
            "Conflicts",
            "ConflictedBy",
            "Before",
            "After",
            "OnSuccess",
            "OnSuccessOf",
            "OnFailure",
            "OnFailureOf",
            "Triggers",
            "TriggeredBy",
            "PropagatesReloadTo",
            "ReloadPropagatedFrom",
            "PropagatesStopTo",
            "StopPropagatedFrom",
            "JoinsNamespaceOf",
            "References",
            "ReferencedBy",
            "InSlice",
            "SliceOf",
            "ConditionArchitecture",
            "ConditionFirmware",
            "ConditionVirtualization",
            "ConditionHost",
            "ConditionKernelCommandLine",
            "ConditionVersion",
            "ConditionCredential",
            "ConditionSecurity",
            "ConditionCapability",
            "ConditionACPower",
            "ConditionMemory",
            "ConditionCPUs",
            "ConditionEnvironment",
            "ConditionCPUFeature",
            "ConditionOSRelease",
            "ConditionMemoryPressure",
            "ConditionCPUPressure",
            "ConditionIOPressure",
            "ConditionNeedsUpdate",
            "ConditionFirstBoot",
            "ConditionPathExists",
            "ConditionPathExistsGlob",
            "ConditionPathIsDirectory",
            "ConditionPathIsSymbolicLink",
            "ConditionPathIsMountPoint",
            "ConditionPathIsReadWrite",
            "ConditionPathIsEncrypted",
            "ConditionPathIsSocket",
            "ConditionDirectoryNotEmpty",
            "ConditionFileNotEmpty",
            "ConditionFileIsExecutable",
            "ConditionUser",
            "ConditionGroup",
            "ConditionControlGroupController",
            "ConditionKernelModuleLoaded",
            "AssertArchitecture",
            "AssertFirmware",
            "AssertVirtualization",
            "AssertHost",
            "AssertKernelCommandLine",
            "AssertVersion",
            "AssertCredential",
            "AssertSecurity",
            "AssertCapability",
            "AssertACPower",
            "AssertMemory",
            "AssertCPUs",
            "AssertEnvironment",
            "AssertCPUFeature",
            "AssertOSRelease",
            "AssertMemoryPressure",
            "AssertCPUPressure",
            "AssertIOPressure",
            "AssertNeedsUpdate",
            "AssertFirstBoot",
            "AssertPathExists",
            "AssertPathExistsGlob",
            "AssertPathIsDirectory",
            "AssertPathIsSymbolicLink",
            "AssertPathIsMountPoint",
            "AssertPathIsReadWrite",
            "AssertPathIsEncrypted",
            "AssertPathIsSocket",
            "AssertDirectoryNotEmpty",
            "AssertFileNotEmpty",
            "AssertFileIsExecutable",
            "AssertUser",
            "AssertGroup",
            "AssertControlGroupController",
            "AssertKernelModuleLoaded",
        ],
    ),
    (
        "timer",
        &[
            "WakeSystem",
            "RemainAfterElapse",
            "Persistent",
            "OnTimezoneChange",
            "OnClockChange",
            "FixedRandomDelay",
            "DeferReactivation",
            "AccuracySec",
            "RandomizedDelaySec",
            "RandomizedOffsetSec",
            "OnActiveSec",
            "OnBootSec",
            "OnStartupSec",
            "OnUnitActiveSec",
            "OnUnitInactiveSec",
            "OnCalendar",
            "Description",
            "SourcePath",
            "OnFailureJobMode",
            "JobTimeoutAction",
            "JobTimeoutRebootArgument",
            "StartLimitAction",
            "FailureAction",
            "SuccessAction",
            "RebootArgument",
            "CollectMode",
            "StopWhenUnneeded",
            "RefuseManualStart",
            "RefuseManualStop",
            "AllowIsolate",
            "IgnoreOnIsolate",
            "SurviveFinalKillSignal",
            "DefaultDependencies",
            "JobTimeoutSec",
            "JobRunningTimeoutSec",
            "StartLimitIntervalSec",
            "StartLimitBurst",
            "SuccessActionExitStatus",
            "FailureActionExitStatus",
            "Documentation",
            "RequiresMountsFor",
            "WantsMountsFor",
            "Markers",
            "Requires",
            "Requisite",
            "Wants",
            "BindsTo",
            "PartOf",
            "Upholds",
            "RequiredBy",
            "RequisiteOf",
            "WantedBy",
            "BoundBy",
            "ConsistsOf",
            "UpheldBy",
            "Conflicts",
            "ConflictedBy",
            "Before",
            "After",
            "OnSuccess",
            "OnSuccessOf",
            "OnFailure",
            "OnFailureOf",
            "Triggers",
            "TriggeredBy",
            "PropagatesReloadTo",
            "ReloadPropagatedFrom",
            "PropagatesStopTo",
            "StopPropagatedFrom",
            "JoinsNamespaceOf",
            "References",
            "ReferencedBy",
            "InSlice",
            "SliceOf",
            "ConditionArchitecture",
            "ConditionFirmware",
            "ConditionVirtualization",
            "ConditionHost",
            "ConditionKernelCommandLine",
            "ConditionVersion",
            "ConditionCredential",
            "ConditionSecurity",
            "ConditionCapability",
            "ConditionACPower",
            "ConditionMemory",
            "ConditionCPUs",
            "ConditionEnvironment",
            "ConditionCPUFeature",
            "ConditionOSRelease",
            "ConditionMemoryPressure",
            "ConditionCPUPressure",
            "ConditionIOPressure",
            "ConditionNeedsUpdate",
            "ConditionFirstBoot",
            "ConditionPathExists",
            "ConditionPathExistsGlob",
            "ConditionPathIsDirectory",
            "ConditionPathIsSymbolicLink",
            "ConditionPathIsMountPoint",
            "ConditionPathIsReadWrite",
            "ConditionPathIsEncrypted",
            "ConditionPathIsSocket",
            "ConditionDirectoryNotEmpty",
            "ConditionFileNotEmpty",
            "ConditionFileIsExecutable",
            "ConditionUser",
            "ConditionGroup",
            "ConditionControlGroupController",
            "ConditionKernelModuleLoaded",
            "AssertArchitecture",
            "AssertFirmware",
            "AssertVirtualization",
            "AssertHost",
            "AssertKernelCommandLine",
            "AssertVersion",
            "AssertCredential",
            "AssertSecurity",
            "AssertCapability",
            "AssertACPower",
            "AssertMemory",
            "AssertCPUs",
            "AssertEnvironment",
            "AssertCPUFeature",
            "AssertOSRelease",
            "AssertMemoryPressure",
            "AssertCPUPressure",
            "AssertIOPressure",
            "AssertNeedsUpdate",
            "AssertFirstBoot",
            "AssertPathExists",
            "AssertPathExistsGlob",
            "AssertPathIsDirectory",
            "AssertPathIsSymbolicLink",
            "AssertPathIsMountPoint",
            "AssertPathIsReadWrite",
            "AssertPathIsEncrypted",
            "AssertPathIsSocket",
            "AssertDirectoryNotEmpty",
            "AssertFileNotEmpty",
            "AssertFileIsExecutable",
            "AssertUser",
            "AssertGroup",
            "AssertControlGroupController",
            "AssertKernelModuleLoaded",
        ],
    ),
    (
        "swap",
        &[
            "Description",
            "SourcePath",
            "OnFailureJobMode",
            "JobTimeoutAction",
            "JobTimeoutRebootArgument",
            "StartLimitAction",
            "FailureAction",
            "SuccessAction",
            "RebootArgument",
            "CollectMode",
            "StopWhenUnneeded",
            "RefuseManualStart",
            "RefuseManualStop",
            "AllowIsolate",
            "IgnoreOnIsolate",
            "SurviveFinalKillSignal",
            "DefaultDependencies",
            "JobTimeoutSec",
            "JobRunningTimeoutSec",
            "StartLimitIntervalSec",
            "StartLimitBurst",
            "SuccessActionExitStatus",
            "FailureActionExitStatus",
            "Documentation",
            "RequiresMountsFor",
            "WantsMountsFor",
            "Markers",
            "Requires",
            "Requisite",
            "Wants",
            "BindsTo",
            "PartOf",
            "Upholds",
            "RequiredBy",
            "RequisiteOf",
            "WantedBy",
            "BoundBy",
            "ConsistsOf",
            "UpheldBy",
            "Conflicts",
            "ConflictedBy",
            "Before",
            "After",
            "OnSuccess",
            "OnSuccessOf",
            "OnFailure",
            "OnFailureOf",
            "Triggers",
            "TriggeredBy",
            "PropagatesReloadTo",
            "ReloadPropagatedFrom",
            "PropagatesStopTo",
            "StopPropagatedFrom",
            "JoinsNamespaceOf",
            "References",
            "ReferencedBy",
            "InSlice",
            "SliceOf",
            "ConditionArchitecture",
            "ConditionFirmware",
            "ConditionVirtualization",
            "ConditionHost",
            "ConditionKernelCommandLine",
            "ConditionVersion",
            "ConditionCredential",
            "ConditionSecurity",
            "ConditionCapability",
            "ConditionACPower",
            "ConditionMemory",
            "ConditionCPUs",
            "ConditionEnvironment",
            "ConditionCPUFeature",
            "ConditionOSRelease",
            "ConditionMemoryPressure",
            "ConditionCPUPressure",
            "ConditionIOPressure",
            "ConditionNeedsUpdate",
            "ConditionFirstBoot",
            "ConditionPathExists",
            "ConditionPathExistsGlob",
            "ConditionPathIsDirectory",
            "ConditionPathIsSymbolicLink",
            "ConditionPathIsMountPoint",
            "ConditionPathIsReadWrite",
            "ConditionPathIsEncrypted",
            "ConditionPathIsSocket",
            "ConditionDirectoryNotEmpty",
            "ConditionFileNotEmpty",
            "ConditionFileIsExecutable",
            "ConditionUser",
            "ConditionGroup",
            "ConditionControlGroupController",
            "ConditionKernelModuleLoaded",
            "AssertArchitecture",
            "AssertFirmware",
            "AssertVirtualization",
            "AssertHost",
            "AssertKernelCommandLine",
            "AssertVersion",
            "AssertCredential",
            "AssertSecurity",
            "AssertCapability",
            "AssertACPower",
            "AssertMemory",
            "AssertCPUs",
            "AssertEnvironment",
            "AssertCPUFeature",
            "AssertOSRelease",
            "AssertMemoryPressure",
            "AssertCPUPressure",
            "AssertIOPressure",
            "AssertNeedsUpdate",
            "AssertFirstBoot",
            "AssertPathExists",
            "AssertPathExistsGlob",
            "AssertPathIsDirectory",
            "AssertPathIsSymbolicLink",
            "AssertPathIsMountPoint",
            "AssertPathIsReadWrite",
            "AssertPathIsEncrypted",
            "AssertPathIsSocket",
            "AssertDirectoryNotEmpty",
            "AssertFileNotEmpty",
            "AssertFileIsExecutable",
            "AssertUser",
            "AssertGroup",
            "AssertControlGroupController",
            "AssertKernelModuleLoaded",
        ],
    ),
    (
        "path",
        &[
            "MakeDirectory",
            "DirectoryMode",
            "PathExists",
            "PathExistsGlob",
            "PathChanged",
            "PathModified",
            "DirectoryNotEmpty",
            "TriggerLimitBurst",
            "PollLimitBurst",
            "TriggerLimitIntervalSec",
            "PollLimitIntervalSec",
            "Description",
            "SourcePath",
            "OnFailureJobMode",
            "JobTimeoutAction",
            "JobTimeoutRebootArgument",
            "StartLimitAction",
            "FailureAction",
            "SuccessAction",
            "RebootArgument",
            "CollectMode",
            "StopWhenUnneeded",
            "RefuseManualStart",
            "RefuseManualStop",
            "AllowIsolate",
            "IgnoreOnIsolate",
            "SurviveFinalKillSignal",
            "DefaultDependencies",
            "JobTimeoutSec",
            "JobRunningTimeoutSec",
            "StartLimitIntervalSec",
            "StartLimitBurst",
            "SuccessActionExitStatus",
            "FailureActionExitStatus",
            "Documentation",
            "RequiresMountsFor",
            "WantsMountsFor",
            "Markers",
            "Requires",
            "Requisite",
            "Wants",
            "BindsTo",
            "PartOf",
            "Upholds",
            "RequiredBy",
            "RequisiteOf",
            "WantedBy",
            "BoundBy",
            "ConsistsOf",
            "UpheldBy",
            "Conflicts",
            "ConflictedBy",
            "Before",
            "After",
            "OnSuccess",
            "OnSuccessOf",
            "OnFailure",
            "OnFailureOf",
            "Triggers",
            "TriggeredBy",
            "PropagatesReloadTo",
            "ReloadPropagatedFrom",
            "PropagatesStopTo",
            "StopPropagatedFrom",
            "JoinsNamespaceOf",
            "References",
            "ReferencedBy",
            "InSlice",
            "SliceOf",
            "ConditionArchitecture",
            "ConditionFirmware",
            "ConditionVirtualization",
            "ConditionHost",
            "ConditionKernelCommandLine",
            "ConditionVersion",
            "ConditionCredential",
            "ConditionSecurity",
            "ConditionCapability",
            "ConditionACPower",
            "ConditionMemory",
            "ConditionCPUs",
            "ConditionEnvironment",
            "ConditionCPUFeature",
            "ConditionOSRelease",
            "ConditionMemoryPressure",
            "ConditionCPUPressure",
            "ConditionIOPressure",
            "ConditionNeedsUpdate",
            "ConditionFirstBoot",
            "ConditionPathExists",
            "ConditionPathExistsGlob",
            "ConditionPathIsDirectory",
            "ConditionPathIsSymbolicLink",
            "ConditionPathIsMountPoint",
            "ConditionPathIsReadWrite",
            "ConditionPathIsEncrypted",
            "ConditionPathIsSocket",
            "ConditionDirectoryNotEmpty",
            "ConditionFileNotEmpty",
            "ConditionFileIsExecutable",
            "ConditionUser",
            "ConditionGroup",
            "ConditionControlGroupController",
            "ConditionKernelModuleLoaded",
            "AssertArchitecture",
            "AssertFirmware",
            "AssertVirtualization",
            "AssertHost",
            "AssertKernelCommandLine",
            "AssertVersion",
            "AssertCredential",
            "AssertSecurity",
            "AssertCapability",
            "AssertACPower",
            "AssertMemory",
            "AssertCPUs",
            "AssertEnvironment",
            "AssertCPUFeature",
            "AssertOSRelease",
            "AssertMemoryPressure",
            "AssertCPUPressure",
            "AssertIOPressure",
            "AssertNeedsUpdate",
            "AssertFirstBoot",
            "AssertPathExists",
            "AssertPathExistsGlob",
            "AssertPathIsDirectory",
            "AssertPathIsSymbolicLink",
            "AssertPathIsMountPoint",
            "AssertPathIsReadWrite",
            "AssertPathIsEncrypted",
            "AssertPathIsSocket",
            "AssertDirectoryNotEmpty",
            "AssertFileNotEmpty",
            "AssertFileIsExecutable",
            "AssertUser",
            "AssertGroup",
            "AssertControlGroupController",
            "AssertKernelModuleLoaded",
        ],
    ),
    (
        "slice",
        &[
            "DevicePolicy",
            "Slice",
            "ManagedOOMSwap",
            "ManagedOOMMemoryPressure",
            "ManagedOOMPreference",
            "MemoryPressureWatch",
            "DelegateSubgroup",
            "ManagedOOMMemoryPressureLimit",
            "MemoryAccounting",
            "MemoryZSwapWriteback",
            "IOAccounting",
            "TasksAccounting",
            "IPAccounting",
            "CoredumpReceive",
            "CPUWeight",
            "StartupCPUWeight",
            "IOWeight",
            "StartupIOWeight",
            "AllowedCPUs",
            "StartupAllowedCPUs",
            "AllowedMemoryNodes",
            "StartupAllowedMemoryNodes",
            "DisableControllers",
            "Delegate",
            "MemoryMin",
            "MemoryLow",
            "MemoryHigh",
            "MemoryMax",
            "MemorySwapMax",
            "MemoryZSwapMax",
            "TasksMax",
            "CPUQuota",
            "CPUQuotaPeriodSec",
            "DeviceAllow",
            "IODeviceWeight",
            "IODeviceLatencyTargetSec",
            "IPAddressAllow",
            "IPAddressDeny",
            "IPIngressFilterPath",
            "IPEgressFilterPath",
            "BPFProgram",
            "SocketBindAllow",
            "SocketBindDeny",
            "MemoryPressureThresholdSec",
            "NFTSet",
            "BindNetworkInterface",
            "ManagedOOMMemoryPressureDurationSec",
            "IOReadBandwidthMax",
            "IOWriteBandwidthMax",
            "IOReadIOPSMax",
            "IOWriteIOPSMax",
            "Description",
            "SourcePath",
            "OnFailureJobMode",
            "JobTimeoutAction",
            "JobTimeoutRebootArgument",
            "StartLimitAction",
            "FailureAction",
            "SuccessAction",
            "RebootArgument",
            "CollectMode",
            "StopWhenUnneeded",
            "RefuseManualStart",
            "RefuseManualStop",
            "AllowIsolate",
            "IgnoreOnIsolate",
            "SurviveFinalKillSignal",
            "DefaultDependencies",
            "JobTimeoutSec",
            "JobRunningTimeoutSec",
            "StartLimitIntervalSec",
            "StartLimitBurst",
            "SuccessActionExitStatus",
            "FailureActionExitStatus",
            "Documentation",
            "RequiresMountsFor",
            "WantsMountsFor",
            "Markers",
            "Requires",
            "Requisite",
            "Wants",
            "BindsTo",
            "PartOf",
            "Upholds",
            "RequiredBy",
            "RequisiteOf",
            "WantedBy",
            "BoundBy",
            "ConsistsOf",
            "UpheldBy",
            "Conflicts",
            "ConflictedBy",
            "Before",
            "After",
            "OnSuccess",
            "OnSuccessOf",
            "OnFailure",
            "OnFailureOf",
            "Triggers",
            "TriggeredBy",
            "PropagatesReloadTo",
            "ReloadPropagatedFrom",
            "PropagatesStopTo",
            "StopPropagatedFrom",
            "JoinsNamespaceOf",
            "References",
            "ReferencedBy",
            "InSlice",
            "SliceOf",
            "ConditionArchitecture",
            "ConditionFirmware",
            "ConditionVirtualization",
            "ConditionHost",
            "ConditionKernelCommandLine",
            "ConditionVersion",
            "ConditionCredential",
            "ConditionSecurity",
            "ConditionCapability",
            "ConditionACPower",
            "ConditionMemory",
            "ConditionCPUs",
            "ConditionEnvironment",
            "ConditionCPUFeature",
            "ConditionOSRelease",
            "ConditionMemoryPressure",
            "ConditionCPUPressure",
            "ConditionIOPressure",
            "ConditionNeedsUpdate",
            "ConditionFirstBoot",
            "ConditionPathExists",
            "ConditionPathExistsGlob",
            "ConditionPathIsDirectory",
            "ConditionPathIsSymbolicLink",
            "ConditionPathIsMountPoint",
            "ConditionPathIsReadWrite",
            "ConditionPathIsEncrypted",
            "ConditionPathIsSocket",
            "ConditionDirectoryNotEmpty",
            "ConditionFileNotEmpty",
            "ConditionFileIsExecutable",
            "ConditionUser",
            "ConditionGroup",
            "ConditionControlGroupController",
            "ConditionKernelModuleLoaded",
            "AssertArchitecture",
            "AssertFirmware",
            "AssertVirtualization",
            "AssertHost",
            "AssertKernelCommandLine",
            "AssertVersion",
            "AssertCredential",
            "AssertSecurity",
            "AssertCapability",
            "AssertACPower",
            "AssertMemory",
            "AssertCPUs",
            "AssertEnvironment",
            "AssertCPUFeature",
            "AssertOSRelease",
            "AssertMemoryPressure",
            "AssertCPUPressure",
            "AssertIOPressure",
            "AssertNeedsUpdate",
            "AssertFirstBoot",
            "AssertPathExists",
            "AssertPathExistsGlob",
            "AssertPathIsDirectory",
            "AssertPathIsSymbolicLink",
            "AssertPathIsMountPoint",
            "AssertPathIsReadWrite",
            "AssertPathIsEncrypted",
            "AssertPathIsSocket",
            "AssertDirectoryNotEmpty",
            "AssertFileNotEmpty",
            "AssertFileIsExecutable",
            "AssertUser",
            "AssertGroup",
            "AssertControlGroupController",
            "AssertKernelModuleLoaded",
        ],
    ),
    (
        "scope",
        &[
            "DevicePolicy",
            "Slice",
            "ManagedOOMSwap",
            "ManagedOOMMemoryPressure",
            "ManagedOOMPreference",
            "MemoryPressureWatch",
            "DelegateSubgroup",
            "ManagedOOMMemoryPressureLimit",
            "MemoryAccounting",
            "MemoryZSwapWriteback",
            "IOAccounting",
            "TasksAccounting",
            "IPAccounting",
            "CoredumpReceive",
            "CPUWeight",
            "StartupCPUWeight",
            "IOWeight",
            "StartupIOWeight",
            "AllowedCPUs",
            "StartupAllowedCPUs",
            "AllowedMemoryNodes",
            "StartupAllowedMemoryNodes",
            "DisableControllers",
            "Delegate",
            "MemoryMin",
            "MemoryLow",
            "MemoryHigh",
            "MemoryMax",
            "MemorySwapMax",
            "MemoryZSwapMax",
            "TasksMax",
            "CPUQuota",
            "CPUQuotaPeriodSec",
            "DeviceAllow",
            "IODeviceWeight",
            "IODeviceLatencyTargetSec",
            "IPAddressAllow",
            "IPAddressDeny",
            "IPIngressFilterPath",
            "IPEgressFilterPath",
            "BPFProgram",
            "SocketBindAllow",
            "SocketBindDeny",
            "MemoryPressureThresholdSec",
            "NFTSet",
            "BindNetworkInterface",
            "ManagedOOMMemoryPressureDurationSec",
            "IOReadBandwidthMax",
            "IOWriteBandwidthMax",
            "IOReadIOPSMax",
            "IOWriteIOPSMax",
            "KillMode",
            "SendSIGHUP",
            "SendSIGKILL",
            "KillSignal",
            "RestartKillSignal",
            "FinalKillSignal",
            "WatchdogSignal",
            "RuntimeMaxSec",
            "RuntimeRandomizedExtraSec",
            "TimeoutStopSec",
            "OOMPolicy",
            "User",
            "Group",
            "Description",
            "SourcePath",
            "OnFailureJobMode",
            "JobTimeoutAction",
            "JobTimeoutRebootArgument",
            "StartLimitAction",
            "FailureAction",
            "SuccessAction",
            "RebootArgument",
            "CollectMode",
            "StopWhenUnneeded",
            "RefuseManualStart",
            "RefuseManualStop",
            "AllowIsolate",
            "IgnoreOnIsolate",
            "SurviveFinalKillSignal",
            "DefaultDependencies",
            "JobTimeoutSec",
            "JobRunningTimeoutSec",
            "StartLimitIntervalSec",
            "StartLimitBurst",
            "SuccessActionExitStatus",
            "FailureActionExitStatus",
            "Documentation",
            "RequiresMountsFor",
            "WantsMountsFor",
            "Markers",
            "Requires",
            "Requisite",
            "Wants",
            "BindsTo",
            "PartOf",
            "Upholds",
            "RequiredBy",
            "RequisiteOf",
            "WantedBy",
            "BoundBy",
            "ConsistsOf",
            "UpheldBy",
            "Conflicts",
            "ConflictedBy",
            "Before",
            "After",
            "OnSuccess",
            "OnSuccessOf",
            "OnFailure",
            "OnFailureOf",
            "Triggers",
            "TriggeredBy",
            "PropagatesReloadTo",
            "ReloadPropagatedFrom",
            "PropagatesStopTo",
            "StopPropagatedFrom",
            "JoinsNamespaceOf",
            "References",
            "ReferencedBy",
            "InSlice",
            "SliceOf",
            "ConditionArchitecture",
            "ConditionFirmware",
            "ConditionVirtualization",
            "ConditionHost",
            "ConditionKernelCommandLine",
            "ConditionVersion",
            "ConditionCredential",
            "ConditionSecurity",
            "ConditionCapability",
            "ConditionACPower",
            "ConditionMemory",
            "ConditionCPUs",
            "ConditionEnvironment",
            "ConditionCPUFeature",
            "ConditionOSRelease",
            "ConditionMemoryPressure",
            "ConditionCPUPressure",
            "ConditionIOPressure",
            "ConditionNeedsUpdate",
            "ConditionFirstBoot",
            "ConditionPathExists",
            "ConditionPathExistsGlob",
            "ConditionPathIsDirectory",
            "ConditionPathIsSymbolicLink",
            "ConditionPathIsMountPoint",
            "ConditionPathIsReadWrite",
            "ConditionPathIsEncrypted",
            "ConditionPathIsSocket",
            "ConditionDirectoryNotEmpty",
            "ConditionFileNotEmpty",
            "ConditionFileIsExecutable",
            "ConditionUser",
            "ConditionGroup",
            "ConditionControlGroupController",
            "ConditionKernelModuleLoaded",
            "AssertArchitecture",
            "AssertFirmware",
            "AssertVirtualization",
            "AssertHost",
            "AssertKernelCommandLine",
            "AssertVersion",
            "AssertCredential",
            "AssertSecurity",
            "AssertCapability",
            "AssertACPower",
            "AssertMemory",
            "AssertCPUs",
            "AssertEnvironment",
            "AssertCPUFeature",
            "AssertOSRelease",
            "AssertMemoryPressure",
            "AssertCPUPressure",
            "AssertIOPressure",
            "AssertNeedsUpdate",
            "AssertFirstBoot",
            "AssertPathExists",
            "AssertPathExistsGlob",
            "AssertPathIsDirectory",
            "AssertPathIsSymbolicLink",
            "AssertPathIsMountPoint",
            "AssertPathIsReadWrite",
            "AssertPathIsEncrypted",
            "AssertPathIsSocket",
            "AssertDirectoryNotEmpty",
            "AssertFileNotEmpty",
            "AssertFileIsExecutable",
            "AssertUser",
            "AssertGroup",
            "AssertControlGroupController",
            "AssertKernelModuleLoaded",
        ],
    ),
];

fn cmd_transient_settings(types: &[String]) {
    // C's verb requires at least one unit type; the Verb dispatcher reports
    // "Too few arguments." when none is given.
    if types.is_empty() {
        eprintln!("Too few arguments.");
        std::process::exit(1);
    }
    // C validates each unit type first (erroring before printing anything for
    // it), then separates multiple types with a blank line.
    for (i, t) in types.iter().enumerate() {
        let props = match TRANSIENT_SETTINGS
            .iter()
            .find(|(name, _)| *name == t.as_str())
        {
            Some(&(_, props)) => props,
            None => {
                eprintln!("Invalid unit type '{t}'.");
                std::process::exit(1);
            }
        };
        if i > 0 {
            println!();
        }
        for p in props {
            println!("{p}");
        }
    }
}

// ── Tests ─────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_arch_table() {
        // 33 architectures in enum order (matches C's _ARCHITECTURE_MAX).
        assert_eq!(ARCH_NAMES.len(), 33);
        assert_eq!(ARCH_NAMES[0], "alpha");
        assert_eq!(ARCH_NAMES[32], "x86-64");
        // The enum order is not alphabetical: the arm64 group precedes arm-be.
        let pos = |n: &str| ARCH_NAMES.iter().position(|&x| x == n).unwrap();
        assert!(pos("arm64-be") < pos("arm-be"));
        // On the x86_64 build/host the native/secondary personalities are known.
        if cfg!(target_arch = "x86_64") {
            let (native, secondary) = native_and_secondary_arch();
            assert_eq!(ARCH_NAMES[native], "x86-64");
            assert_eq!(secondary.map(|s| ARCH_NAMES[s]), Some("x86"));
        }
    }

    #[test]
    fn test_format_timespan_full() {
        // Microsecond accuracy (matches `systemd-analyze timespan`): a whole
        // second has no decimal, a fractional sub-minute value shows 6 decimals,
        // and a single microsecond is not lost.
        assert_eq!(format_timespan_full(1_000_000, 1), "1s");
        assert_eq!(format_timespan_full(1_500_000, 1), "1.500000s");
        assert_eq!(format_timespan_full(1_000_001, 1), "1.000001s");
        assert_eq!(format_timespan_full(500_000, 1), "500ms");
        assert_eq!(format_timespan_full(1, 1), "1us");
        assert_eq!(format_timespan_full(90_000_000, 1), "1min 30s");
        assert_eq!(format_timespan_full(0, 1), "0");
        assert_eq!(format_timespan_full(u64::MAX, 1), "infinity");
        // Coarser (millisecond) accuracy trims the decimal to 3 places.
        assert_eq!(format_timespan_full(1_500_000, USEC_PER_MSEC), "1.500s");
    }

    #[test]
    fn test_timestamp_year_bounds() {
        // Out of C's [1970, 9999] range must be rejected, not overflow-panic.
        assert!(parse_timestamp("1969-06-15 00:00:00 UTC").is_err());
        assert!(parse_timestamp("10000-01-01 00:00:00 UTC").is_err());
        assert!(parse_timestamp("999999999999-01-01 00:00:00").is_err());
        // The boundaries are accepted.
        assert!(parse_timestamp("1970-01-01 00:00:00 UTC").is_ok());
        assert!(parse_timestamp("9999-12-31 23:59:59 UTC").is_ok());
    }

    #[test]
    fn test_compare_kernel_versions_strverscmp() {
        // strverscmp_improved semantics (matches C, verified differentially).
        // The '~' pre-release and '-'/'.' segment rules the old naive impl missed:
        assert!(compare_kernel_versions("1~rc1", "1") < 0);
        assert!(compare_kernel_versions("1.0-1", "1.0-2") < 0);
        assert!(compare_kernel_versions("4.5~alpha1", "4.5") < 0);
        assert_eq!(compare_kernel_versions("2.0", "2.0"), 0);
        assert!(compare_kernel_versions("1", "2") < 0);
        assert!(compare_kernel_versions("2", "1") > 0);
        // Leading zeros are ignored: 007 == 7.
        assert_eq!(compare_kernel_versions("007", "7"), 0);
        // The documented ascending sort order from string-util-fundamental.c.
        let ascending = [
            "122.1",
            "123~rc1-1",
            "123",
            "123-a",
            "123-a.1",
            "123-1",
            "123-1.1",
            "123^post1",
            "123.a-1",
            "123.1-1",
            "123a-1",
            "124-1",
        ];
        for pair in ascending.windows(2) {
            assert!(
                compare_kernel_versions(pair[0], pair[1]) < 0,
                "expected {} < {}",
                pair[0],
                pair[1]
            );
            assert!(
                compare_kernel_versions(pair[1], pair[0]) > 0,
                "expected {} > {}",
                pair[1],
                pair[0]
            );
        }
        // Typical kernel versions still order numerically.
        assert!(compare_kernel_versions("5.11.0", "5.11.1") < 0);
        assert!(compare_kernel_versions("6.1", "6.1.0") < 0);
    }

    #[test]
    fn fuzz_time_parsers_never_panic() {
        // parse_timestamp and TimeSpan::parse take user/unit-file strings and do
        // arithmetic that must not overflow-panic (an out-of-range year, a huge
        // "+N" offset, and a huge "@epoch" all did). Fuzz both with random
        // time-ish strings under catch_unwind, with a 30s wall-clock guard.
        const TOKENS: &[&str] = &[
            "-",
            ":",
            ".",
            " ",
            "T",
            "UTC",
            "@",
            "+",
            "!",
            "/",
            "ago",
            "now",
            "today",
            "tomorrow",
            "yesterday",
            "epoch",
            "0",
            "1970",
            "2024",
            "9999",
            "10000",
            "999999999999",
            "-5",
            "01",
            "12",
            "31",
            "24",
            "60",
            "18446744073709551615",
            "s",
            "min",
            "h",
            "d",
            "w",
            "month",
            "y",
            "ms",
            "us",
            "5min",
            "1h30",
            "Mon",
            "500000",
            "1.5",
            "@0",
            "@1704110400",
        ];
        let handle = std::thread::spawn(|| {
            let mut state: u64 = 0x71e5_7a3b_1234_5678;
            let mut next = || {
                state = state
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1_442_695_040_888_963_407);
                (state >> 33) as u32
            };
            for _ in 0..50_000u32 {
                let ntok = (next() % 8) as usize;
                let mut input = String::new();
                for _ in 0..ntok {
                    if next() % 6 == 0 {
                        input.push(char::from_u32(next() % 0x100).unwrap_or('?'));
                    } else {
                        input.push_str(TOKENS[(next() as usize) % TOKENS.len()]);
                    }
                }
                let buf = input.clone();
                let res = std::panic::catch_unwind(move || {
                    let _ = parse_timestamp(&input);
                    let _ = TimeSpan::parse(&input);
                });
                assert!(res.is_ok(), "time parser panicked on: {buf:?}");
            }
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while !handle.is_finished() {
            assert!(
                std::time::Instant::now() < deadline,
                "time-parser fuzz did not finish in 30s -- an input hangs a parser"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        handle.join().expect("fuzz worker panicked");
    }

    // ── Plot tests ────────────────────────────────────────────────────────

    #[test]
    fn test_unit_color_service() {
        assert_eq!(unit_color("foo.service"), "#729fcf");
    }

    #[test]
    fn test_unit_color_target() {
        assert_eq!(unit_color("default.target"), "#4e9a06");
    }

    #[test]
    fn test_unit_color_socket() {
        assert_eq!(unit_color("dbus.socket"), "#ef2929");
    }

    #[test]
    fn test_unit_color_mount() {
        assert_eq!(unit_color("tmp.mount"), "#ad7fa8");
    }

    #[test]
    fn test_unit_color_timer() {
        assert_eq!(unit_color("foo.timer"), "#fcaf3e");
    }

    #[test]
    fn test_unit_color_unknown() {
        assert_eq!(unit_color("something"), "#888a85");
    }

    // ── ELF inspection tests ──────────────────────────────────────────────

    #[test]
    fn test_elf_read_u16_le() {
        let data = [0x01, 0x02];
        assert_eq!(elf_read_u16(&data, 0, true), 0x0201);
    }

    #[test]
    fn test_elf_read_u16_be() {
        let data = [0x01, 0x02];
        assert_eq!(elf_read_u16(&data, 0, false), 0x0102);
    }

    #[test]
    fn test_elf_read_u32_le() {
        let data = [0x01, 0x02, 0x03, 0x04];
        assert_eq!(elf_read_u32(&data, 0, true), 0x04030201);
    }

    #[test]
    fn test_elf_read_u32_be() {
        let data = [0x01, 0x02, 0x03, 0x04];
        assert_eq!(elf_read_u32(&data, 0, false), 0x01020304);
    }

    #[test]
    fn test_elf_read_u64_le() {
        let data = [0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08];
        assert_eq!(elf_read_u64(&data, 0, true), 0x0807060504030201);
    }

    #[test]
    fn test_elf_machine_name_x86_64() {
        assert_eq!(elf_machine_name(0x3E), "x86-64");
    }

    #[test]
    fn test_elf_machine_name_aarch64() {
        assert_eq!(elf_machine_name(0xB7), "AArch64");
    }

    #[test]
    fn test_elf_machine_name_unknown() {
        assert_eq!(elf_machine_name(0xFF), "unknown");
    }

    #[test]
    fn test_elf_osabi_name_linux() {
        assert_eq!(elf_osabi_name(3), "GNU/Linux");
    }

    #[test]
    fn test_elf_osabi_name_sysv() {
        assert_eq!(elf_osabi_name(0), "UNIX System V");
    }

    #[test]
    fn test_elf_type_name_exec() {
        assert_eq!(elf_type_name(2), "EXEC (Executable)");
    }

    #[test]
    fn test_elf_type_name_dyn() {
        assert_eq!(elf_type_name(3), "DYN (Shared object)");
    }

    #[test]
    fn test_inspect_elf_not_elf() {
        // Create a temp file that's not an ELF
        let tmp = "/tmp/systemd-analyze-test-not-elf";
        fs::write(tmp, b"this is not an ELF file").unwrap();
        let result = inspect_elf_file(tmp);
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("Not an ELF"));
        let _ = fs::remove_file(tmp);
    }

    #[test]
    fn test_inspect_elf_nonexistent() {
        let result = inspect_elf_file("/nonexistent/path/to/elf");
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("Cannot open"));
    }

    #[test]
    fn test_inspect_elf_self() {
        // Inspect our own binary (should be a valid ELF)
        let exe = std::env::current_exe().unwrap();
        let result = inspect_elf_file(exe.to_str().unwrap());
        assert!(result.is_ok());
    }

    // ── Image policy tests ────────────────────────────────────────────────

    #[test]
    fn test_normalize_image_policy_allow() {
        let result = normalize_image_policy("allow").unwrap();
        assert!(result.contains("verity"));
        assert!(result.contains("unprotected"));
    }

    #[test]
    fn test_normalize_image_policy_deny() {
        let result = normalize_image_policy("deny").unwrap();
        assert_eq!(result, "*=absent");
    }

    #[test]
    fn test_normalize_image_policy_ignore() {
        let result = normalize_image_policy("ignore").unwrap();
        assert_eq!(result, "*=ignore");
    }

    #[test]
    fn test_normalize_image_policy_custom() {
        let result = normalize_image_policy("root=verity+signed:swap=absent").unwrap();
        assert_eq!(result, "root=verity+signed:swap=absent");
    }

    #[test]
    fn test_normalize_image_policy_wildcard() {
        let result = normalize_image_policy("*=unprotected").unwrap();
        assert_eq!(result, "*=unprotected");
    }

    #[test]
    fn test_normalize_image_policy_empty() {
        assert!(normalize_image_policy("").is_err());
    }

    #[test]
    fn test_normalize_image_policy_unknown_partition() {
        assert!(normalize_image_policy("foobar=verity").is_err());
    }

    #[test]
    fn test_normalize_image_policy_unknown_use() {
        assert!(normalize_image_policy("root=foobar").is_err());
    }

    #[test]
    fn test_parse_partition_policy_valid() {
        let (part, uses) = parse_partition_policy("root=verity+signed").unwrap();
        assert_eq!(part, "root");
        assert_eq!(uses, vec!["verity", "signed"]);
    }

    #[test]
    fn test_parse_partition_policy_missing_eq() {
        assert!(parse_partition_policy("rootverity").is_err());
    }

    // ── PCR tests ─────────────────────────────────────────────────────────

    #[test]
    fn test_pcr_description_known() {
        assert_eq!(pcr_description(0), "SRTM Contents (platform firmware)");
        assert_eq!(pcr_description(7), "Secure Boot Policy");
        assert_eq!(
            pcr_description(11),
            "Unified Kernel Image components (sd-stub)"
        );
    }

    #[test]
    fn test_pcr_description_dynamic() {
        assert_eq!(pcr_description(16), "Dynamic/User defined");
        assert_eq!(pcr_description(23), "Dynamic/User defined");
    }

    #[test]
    fn test_pcr_description_unknown() {
        assert_eq!(pcr_description(24), "Unknown");
    }

    // TimeSpan parsing tests

    #[test]
    fn test_timespan_parse_seconds() {
        let ts = TimeSpan::parse("5s").unwrap();
        assert_eq!(ts.usec, 5 * USEC_PER_SEC);
    }

    #[test]
    fn test_timespan_parse_minutes() {
        let ts = TimeSpan::parse("3min").unwrap();
        assert_eq!(ts.usec, 3 * USEC_PER_MINUTE);
    }

    #[test]
    fn test_timespan_parse_hours() {
        let ts = TimeSpan::parse("2h").unwrap();
        assert_eq!(ts.usec, 2 * USEC_PER_HOUR);
    }

    #[test]
    fn test_timespan_parse_days() {
        let ts = TimeSpan::parse("1d").unwrap();
        assert_eq!(ts.usec, USEC_PER_DAY);
    }

    #[test]
    fn test_timespan_parse_weeks() {
        let ts = TimeSpan::parse("2w").unwrap();
        assert_eq!(ts.usec, 2 * USEC_PER_WEEK);
    }

    #[test]
    fn test_timespan_parse_milliseconds() {
        let ts = TimeSpan::parse("500ms").unwrap();
        assert_eq!(ts.usec, 500 * USEC_PER_MSEC);
    }

    #[test]
    fn test_timespan_parse_microseconds() {
        let ts = TimeSpan::parse("100us").unwrap();
        assert_eq!(ts.usec, 100);
    }

    #[test]
    fn test_timespan_parse_compound() {
        let ts = TimeSpan::parse("1h 30min").unwrap();
        assert_eq!(ts.usec, USEC_PER_HOUR + 30 * USEC_PER_MINUTE);
    }

    #[test]
    fn test_timespan_parse_compound_no_space() {
        let ts = TimeSpan::parse("2h30min").unwrap();
        assert_eq!(ts.usec, 2 * USEC_PER_HOUR + 30 * USEC_PER_MINUTE);
    }

    #[test]
    fn test_timespan_parse_infinity() {
        let ts = TimeSpan::parse("infinity").unwrap();
        assert_eq!(ts.usec, u64::MAX);
    }

    #[test]
    fn test_timespan_parse_bare_number() {
        // A bare number is seconds, matching C `systemd-analyze timespan`
        // (verified against the C binary in tests/differential_vs_c.rs).
        let ts = TimeSpan::parse("5000000").unwrap();
        assert_eq!(ts.usec, 5_000_000 * USEC_PER_SEC);
    }

    #[test]
    fn test_timespan_parse_full_word() {
        let ts = TimeSpan::parse("3 seconds").unwrap();
        assert_eq!(ts.usec, 3 * USEC_PER_SEC);
    }

    #[test]
    fn test_timespan_parse_error() {
        assert!(TimeSpan::parse("foobar").is_err());
    }

    #[test]
    fn test_timespan_display_zero() {
        let ts = TimeSpan { usec: 0 };
        assert_eq!(ts.to_string(), "0");
    }

    #[test]
    fn test_timespan_display_seconds() {
        let ts = TimeSpan {
            usec: 5 * USEC_PER_SEC,
        };
        assert_eq!(ts.to_string(), "5s");
    }

    #[test]
    fn test_timespan_display_compound() {
        let ts = TimeSpan {
            usec: USEC_PER_HOUR + 30 * USEC_PER_MINUTE + 15 * USEC_PER_SEC,
        };
        assert_eq!(ts.to_string(), "1h 30min 15s");
    }

    #[test]
    fn test_timespan_display_infinity() {
        let ts = TimeSpan { usec: u64::MAX };
        assert_eq!(ts.to_string(), "infinity");
    }

    // Calendar parsing tests

    #[test]
    fn test_calendar_parse_daily() {
        let spec = CalendarSpec::parse("daily").unwrap();
        assert_eq!(spec.normalized(), "*-*-* 00:00:00");
    }

    #[test]
    fn test_calendar_parse_weekly() {
        let spec = CalendarSpec::parse("weekly").unwrap();
        assert_eq!(spec.normalized(), "Mon *-*-* 00:00:00");
    }

    #[test]
    fn test_calendar_parse_monthly() {
        let spec = CalendarSpec::parse("monthly").unwrap();
        assert_eq!(spec.normalized(), "*-*-01 00:00:00");
    }

    #[test]
    fn test_calendar_parse_yearly() {
        let spec = CalendarSpec::parse("yearly").unwrap();
        assert_eq!(spec.normalized(), "*-01-01 00:00:00");
    }

    #[test]
    fn test_calendar_parse_hourly() {
        let spec = CalendarSpec::parse("hourly").unwrap();
        assert_eq!(spec.normalized(), "*-*-* *:00:00");
    }

    #[test]
    fn test_calendar_parse_minutely() {
        let spec = CalendarSpec::parse("minutely").unwrap();
        assert_eq!(spec.normalized(), "*-*-* *:*:00");
    }

    #[test]
    fn test_calendar_parse_quarterly() {
        let spec = CalendarSpec::parse("quarterly").unwrap();
        assert_eq!(spec.normalized(), "*-01,04,07,10-01 00:00:00");
    }

    #[test]
    fn test_calendar_parse_custom() {
        let spec = CalendarSpec::parse("*-*-* 06:00:00").unwrap();
        assert_eq!(spec.normalized(), "*-*-* 06:00:00");
    }

    #[test]
    fn test_calendar_parse_empty_error() {
        assert!(CalendarSpec::parse("").is_err());
    }

    #[test]
    fn test_calendar_next_elapse_daily() {
        use libsystemd::calendar_spec::DateTime;
        let spec = CalendarSpec::parse("daily").unwrap();
        let after = DateTime {
            year: 2025,
            month: 1,
            day: 1,
            hour: 0,
            minute: 0,
            second: 1,
        };
        let next = spec.next_elapse(after).unwrap();
        assert_eq!(next.day, 2);
        assert_eq!(next.hour, 0);
    }

    #[test]
    fn test_calendar_next_elapse_complex() {
        use libsystemd::calendar_spec::DateTime;
        let spec = CalendarSpec::parse("Mon..Fri *-*-* 09:00:00").unwrap();
        // 2025-06-14 is Saturday
        let after = DateTime {
            year: 2025,
            month: 6,
            day: 14,
            hour: 10,
            minute: 0,
            second: 0,
        };
        let next = spec.next_elapse(after).unwrap();
        assert_eq!(next.day, 16); // Monday
        assert_eq!(next.hour, 9);
    }

    // Timestamp parsing tests

    #[test]
    fn test_timestamp_now() {
        let ts = parse_timestamp("now").unwrap();
        let dur = ts.duration_since(UNIX_EPOCH).unwrap();
        assert!(dur.as_secs() > 0);
    }

    #[test]
    fn test_timestamp_epoch() {
        let ts = parse_timestamp("epoch").unwrap();
        assert_eq!(ts, UNIX_EPOCH);
    }

    #[test]
    fn test_timestamp_at_epoch() {
        let ts = parse_timestamp("@0").unwrap();
        assert_eq!(ts, UNIX_EPOCH);
    }

    #[test]
    fn test_timestamp_at_value() {
        let ts = parse_timestamp("@1700000000").unwrap();
        let dur = ts.duration_since(UNIX_EPOCH).unwrap();
        assert_eq!(dur.as_secs(), 1_700_000_000);
    }

    #[test]
    fn test_timestamp_bare_time_is_today() {
        // A date-less time is "today at that time" (C parses these). Assert the
        // time-of-day only, so the test does not depend on today's date.
        let tod = |s: &str| {
            parse_timestamp(s)
                .unwrap()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_secs()
                % 86400
        };
        assert_eq!(tod("12:00:00"), 12 * 3600);
        assert_eq!(tod("01:02"), 3600 + 2 * 60);
        assert_eq!(tod("23:59:59"), 23 * 3600 + 59 * 60 + 59);
    }

    #[test]
    fn test_timestamp_datetime() {
        let ts = parse_timestamp("2023-11-14 12:00:00").unwrap();
        let dur = ts.duration_since(UNIX_EPOCH).unwrap();
        // 2023-11-14 12:00:00 UTC = 1699963200
        assert!(dur.as_secs() > 1_699_900_000);
        assert!(dur.as_secs() < 1_700_100_000);
    }

    #[test]
    fn test_timestamp_utc_suffix_keeps_seconds() {
        // Regression: a trailing " UTC" used to glue onto the seconds field and
        // zero it out ("23:59:59 UTC" -> 23:59:00). Verified against C.
        let ts = parse_timestamp("2024-12-31 23:59:59 UTC").unwrap();
        let dur = ts.duration_since(UNIX_EPOCH).unwrap();
        assert_eq!(dur.as_secs(), 1_735_689_599);
    }

    #[test]
    fn test_timestamp_fractional_seconds() {
        let ts = parse_timestamp("2024-01-01 12:00:00.5 UTC").unwrap();
        let dur = ts.duration_since(UNIX_EPOCH).unwrap();
        assert_eq!(dur.as_secs(), 1_704_110_400);
        assert_eq!(dur.subsec_micros(), 500_000);
    }

    #[test]
    fn test_timestamp_epoch_fractional() {
        let ts = parse_timestamp("@1704110400.25").unwrap();
        let dur = ts.duration_since(UNIX_EPOCH).unwrap();
        assert_eq!(dur.as_secs(), 1_704_110_400);
        assert_eq!(dur.subsec_micros(), 250_000);
    }

    #[test]
    fn test_timestamp_leading_weekday() {
        // 2024-01-01 is a Monday: the correct weekday is accepted, ...
        let ts = parse_timestamp("Mon 2024-01-01 12:00:00 UTC").unwrap();
        assert_eq!(
            ts.duration_since(UNIX_EPOCH).unwrap().as_secs(),
            1_704_110_400
        );
    }

    #[test]
    fn test_timestamp_wrong_weekday_rejected() {
        // ... and a wrong weekday is rejected, matching C.
        assert!(parse_timestamp("Tue 2024-01-01 12:00:00 UTC").is_err());
    }

    #[test]
    fn test_timestamp_relative_plus() {
        let before = SystemTime::now();
        let ts = parse_timestamp("+5s").unwrap();
        let after = SystemTime::now();
        assert!(ts > before);
        let dur = ts.duration_since(after).unwrap_or_default();
        // Should be roughly 5 seconds from now (within 1 second tolerance)
        assert!(dur.as_secs() <= 6);
    }

    #[test]
    fn test_timestamp_invalid() {
        assert!(parse_timestamp("not-a-timestamp").is_err());
    }

    // Date conversion tests

    #[test]
    fn test_days_from_civil_epoch() {
        assert_eq!(days_from_civil(1970, 1, 1), 0);
    }

    #[test]
    fn test_days_from_civil_day2() {
        assert_eq!(days_from_civil(1970, 1, 2), 1);
    }

    #[test]
    fn test_days_from_civil_2000() {
        // 2000-01-01 is day 10957
        assert_eq!(days_from_civil(2000, 1, 1), 10957);
    }

    #[test]
    fn test_civil_from_days_epoch() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
    }

    #[test]
    fn test_civil_from_days_2000() {
        assert_eq!(civil_from_days(10957), (2000, 1, 1));
    }

    #[test]
    fn test_civil_roundtrip() {
        for &(y, m, d) in &[(1970, 1, 1), (2000, 2, 29), (2023, 12, 31), (1999, 6, 15)] {
            let days = days_from_civil(y, m, d);
            assert_eq!(civil_from_days(days), (y, m, d));
        }
    }

    #[test]
    fn test_weekday_epoch() {
        // 1970-01-01 was a Thursday (index 0 in our system)
        assert_eq!(weekday_from_days(0), 0); // Thursday
    }

    // Format tests

    #[test]
    fn test_format_usec_zero() {
        assert_eq!(format_usec(0), "0");
    }

    #[test]
    fn test_format_usec_microseconds() {
        assert_eq!(format_usec(500), "500us");
    }

    #[test]
    fn test_format_usec_milliseconds() {
        assert_eq!(format_usec(5000), "5ms");
    }

    #[test]
    fn test_format_usec_seconds() {
        assert_eq!(format_usec(1_500_000), "1.500s");
    }

    #[test]
    fn test_format_usec_minutes() {
        let ts = TimeSpan {
            usec: 2 * USEC_PER_MINUTE + 30 * USEC_PER_SEC,
        };
        assert_eq!(ts.to_string(), "2min 30s");
    }

    // Weekday parsing tests (via CalendarSpec)

    #[test]
    fn test_weekday_parsing() {
        assert!(CalendarSpec::parse("Mon *-*-* 00:00:00").is_ok());
        assert!(CalendarSpec::parse("Fri *-*-* 00:00:00").is_ok());
        assert!(CalendarSpec::parse("Sun *-*-* 00:00:00").is_ok());
        // "Foo" is not a weekday, so it should be treated as a date/time part
        // and fail to parse as a valid date
        assert!(CalendarSpec::parse("Foo *-*-* 00:00:00").is_err());
    }

    // Unit paths tests

    #[test]
    fn test_system_unit_paths_not_empty() {
        let paths = system_unit_paths();
        assert!(!paths.is_empty());
        assert!(
            paths
                .iter()
                .any(|p| p == &PathBuf::from("/etc/systemd/system"))
        );
    }

    #[test]
    fn test_user_unit_paths_not_empty() {
        let paths = user_unit_paths();
        assert!(!paths.is_empty());
    }

    // Verify tests

    #[test]
    fn test_verify_nonexistent_file() {
        let issues = verify_unit_file("/nonexistent/test.service");
        assert!(!issues.is_empty());
        assert!(issues[0].contains("Cannot open"));
    }

    #[test]
    fn test_verify_privatepids_forking_incompatible() {
        let path = std::env::temp_dir().join("test-verify-ppfork.service");
        std::fs::write(
            &path,
            "[Service]\nExecStart=echo hi\nPrivatePIDs=yes\nType=forking\n",
        )
        .unwrap();
        let issues = verify_unit_file(path.to_str().unwrap());
        let _ = std::fs::remove_file(&path);
        assert!(
            issues
                .iter()
                .any(|i| i.contains("forking") && i.contains("PrivatePIDs")),
            "expected a PrivatePIDs/forking incompatibility issue, got {issues:?}"
        );
    }

    #[test]
    fn test_verify_privatepids_oneshot_ok() {
        let path = std::env::temp_dir().join("test-verify-pponeshot.service");
        std::fs::write(
            &path,
            "[Service]\nExecStart=echo hi\nPrivatePIDs=yes\nType=oneshot\n",
        )
        .unwrap();
        let issues = verify_unit_file(path.to_str().unwrap());
        let _ = std::fs::remove_file(&path);
        assert!(
            issues.iter().any(|i| i.ends_with(": OK")),
            "expected OK for a valid PrivatePIDs=yes oneshot, got {issues:?}"
        );
    }

    // Condition tests

    #[test]
    fn test_condition_path_exists_root() {
        let (met, _) = evaluate_condition("ConditionPathExists=/");
        assert!(met);
    }

    #[test]
    fn test_condition_path_exists_missing() {
        let (met, _) = evaluate_condition("ConditionPathExists=/nonexistent/path/foobar");
        assert!(!met);
    }

    #[test]
    fn test_condition_path_is_directory() {
        let (met, _) = evaluate_condition("ConditionPathIsDirectory=/tmp");
        assert!(met);
    }

    #[test]
    fn test_condition_path_is_directory_file() {
        let (met, _) = evaluate_condition("ConditionPathIsDirectory=/etc/hostname");
        // /etc/hostname might not exist in all test environments
        // but if it does, it's not a directory
        if Path::new("/etc/hostname").exists() {
            assert!(!met);
        }
    }

    #[test]
    fn test_condition_invalid_format() {
        let (met, reason) = evaluate_condition("garbage");
        assert!(!met);
        assert!(reason.contains("Invalid"));
    }

    #[test]
    fn test_condition_unknown_type() {
        let (met, reason) = evaluate_condition("ConditionFoo=bar");
        assert!(!met);
        assert!(reason.contains("Unknown"));
    }

    #[test]
    fn test_condition_first_boot_handled() {
        // Regression: FirstBoot used to fall through to "Unknown condition
        // type". It must now be recognized and produce a real verdict.
        for expr in ["ConditionFirstBoot=no", "AssertFirstBoot=yes"] {
            let (_, reason) = evaluate_condition(expr);
            assert!(
                reason == "met" || reason == "not met",
                "{expr} should be handled, got: {reason}"
            );
        }
    }

    #[test]
    fn test_parse_boolean_c() {
        for t in ["1", "yes", "y", "true", "t", "on"] {
            assert_eq!(parse_boolean_c(t), Some(true), "{t}");
        }
        for f in ["0", "no", "n", "false", "f", "off"] {
            assert_eq!(parse_boolean_c(f), Some(false), "{f}");
        }
        // Case-sensitive and strict, like C's parse_boolean().
        assert_eq!(parse_boolean_c("Yes"), None);
        assert_eq!(parse_boolean_c("maybe"), None);
    }

    // Boot timing tests

    #[test]
    fn test_read_boot_timing_no_panic() {
        let _bt = read_boot_timing();
    }

    #[test]
    fn test_read_unit_timings_no_panic() {
        let _timings = read_unit_timings();
    }

    // Detect virtualization test

    #[test]
    fn test_detect_virtualization_no_panic() {
        let _v = detect_virtualization();
    }

    // Format timestamp test

    #[test]
    fn test_format_timestamp_epoch() {
        let s = format_timestamp(UNIX_EPOCH);
        assert!(s.contains("1970"));
        assert!(s.contains("Thu"));
    }

    #[test]
    fn test_format_timestamp_2000() {
        let t = UNIX_EPOCH + Duration::from_secs(946684800); // 2000-01-01 00:00:00 UTC
        let s = format_timestamp(t);
        assert!(s.contains("2000"));
    }

    // Hostname test

    #[test]
    fn test_hostname_no_panic() {
        let _h = hostname();
    }

    // Unit timing tests

    #[test]
    fn test_unit_timing_duration() {
        let t = UnitTiming {
            name: "test.service".to_string(),
            activating_us: 1000,
            active_us: 5000,
        };
        assert_eq!(t.duration_us(), 4000);
    }

    #[test]
    fn test_unit_timing_duration_zero() {
        let t = UnitTiming {
            name: "test.service".to_string(),
            activating_us: 5000,
            active_us: 5000,
        };
        assert_eq!(t.duration_us(), 0);
    }

    #[test]
    fn test_unit_timing_duration_saturating() {
        let t = UnitTiming {
            name: "test.service".to_string(),
            activating_us: 10000,
            active_us: 5000,
        };
        assert_eq!(t.duration_us(), 0);
    }

    // Find unit file test

    #[test]
    fn test_find_unit_file_nonexistent() {
        assert!(find_unit_file("nonexistent-unit-name-12345.service").is_none());
    }

    // Parse time unit edge cases

    #[test]
    fn test_parse_time_unit_empty() {
        // No unit defaults to seconds, matching C `systemd-analyze timespan`.
        let (mult, len) = parse_time_unit("").unwrap();
        assert_eq!(mult, USEC_PER_SEC);
        assert_eq!(len, 0);
    }

    #[test]
    fn test_parse_time_unit_unknown() {
        assert!(parse_time_unit("foobar").is_err());
    }

    // Normalize calendar expression (via CalendarSpec::normalized)

    #[test]
    fn test_normalize_calendar_date_only() {
        let spec = CalendarSpec::parse("2023-12-25").unwrap();
        let norm = spec.normalized();
        assert!(norm.contains("2023-12-25"));
        assert!(norm.contains("00:00:00"));
    }

    #[test]
    fn test_normalize_calendar_time_only() {
        let spec = CalendarSpec::parse("12:30").unwrap();
        let norm = spec.normalized();
        assert!(norm.contains("12:30:00"));
    }

    #[test]
    fn test_normalize_calendar_with_dow() {
        let spec = CalendarSpec::parse("Mon *-*-* 09:00").unwrap();
        let norm = spec.normalized();
        assert!(norm.starts_with("Mon"));
        assert!(norm.contains("09:00:00"));
    }
}
