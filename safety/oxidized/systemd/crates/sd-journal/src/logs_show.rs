//! `src/shared/logs-show.c`: how entries of the journal are shown, and finding boots and invocations in it.

use std::borrow::Cow;
use std::io::Write;
use std::os::fd::{AsFd, AsRawFd};
use std::sync::atomic::{AtomicU32, Ordering};

use indexmap::{IndexMap, IndexSet};
use sd_basic::ansi_color::{
    ansi_blue, ansi_green, ansi_grey, ansi_highlight, ansi_normal, ansi_underline,
};
use sd_basic::format_util::format_bytes;
use sd_basic::glyph_util::{Glyph, glyph};
use sd_basic::id128::{Id128, id128_get_boot, sd_id128_from_string, sd_id128_get_boot};
use sd_basic::locale_util::is_locale_utf8;
use sd_basic::log::{LOG_DEBUG, LOG_INFO, log_enabled};
use sd_basic::namespace_util::{NamespaceSelection, namespace_open};
use sd_basic::parse_util::safe_atou64;
use sd_basic::process_util::{
    ForkFlags, ForkResult, WaitFlags, namespace_fork, pidref_wait_for_terminate_and_check,
};
use sd_basic::rlimit_util::rlimit_nofile_bump;
use sd_basic::runtime_scope::RuntimeScope;
use sd_basic::sd_messages::SD_MESSAGE_COREDUMP;
use sd_basic::string_util::{
    WHITESPACE, ellipsize, find_line_startswith, strcspn, strip_tab_ansi_bytes,
};
use sd_basic::terminal_util::{LogColors, columns, get_log_colors};
use sd_basic::time::{
    DualTimestamp, TimestampStyle, USEC_INFINITY, USEC_PER_SEC, Usec, format_timestamp_style,
    localtime_or_gmtime_usec, map_clock_usec_raw, usec_sub_unsigned,
};
use sd_basic::user_util::{UID_INVALID, UserCredsFlags, get_user_creds_uid, uid_is_valid};
use sd_basic::utf8::{utf8_is_printable, utf8_is_printable_newline};
use sd_basic::web_util::documentation_url_is_valid;
use sd_basic::{Errno, Result, log_debug, log_debug_errno, log_error_errno};
use sd_bus::bus_container::container_get_leader;
use sd_shared::output_mode::{OutputFlags, OutputMode};
use sd_shared::pretty_print::{terminal_urlify, terminal_urlify_path, urlify_enabled};
use sd_varlink::json::{FormatFlags, Map, Value, byte_array, dump};

use crate::Data;
use crate::journal_file::{journal_field_valid, valid_monotonic, valid_realtime};
use crate::journal_util::journal_access_blocked;
use crate::sd_journal::*;
use crate::sigbus::sigbus_install;

/// Up to three lines (each up to 100 characters) or 300 characters, whichever is less.
const PRINT_LINE_THRESHOLD: usize = 3;
const PRINT_CHAR_THRESHOLD: usize = 300;

const JSON_THRESHOLD: usize = 4096;

const HIGH_RLIMIT_NOFILE: u32 = 512 * 1024;

/// Writing to memory does not fail.
macro_rules! put {
    ($out:expr, $($arg:tt)+) => {{ let _ = write!($out, $($arg)+); }};
}

/// What `%.*s` prints of a string: nothing after a NUL byte.
fn printf_str(s: &[u8]) -> &[u8] {
    match s.iter().position(|b| *b == 0) {
        Some(n) => &s[..n],
        None => s,
    }
}

/// Errors that only say that this entry cannot be read
fn is_corruption(e: Errno) -> bool {
    matches!(e, Errno::EBADMSG | Errno::EADDRNOTAVAIL)
}

/// Most of what there is consists of printable ASCII, for which decoding is a waste of time.
fn is_printable(s: &[u8]) -> bool {
    s.iter().all(|b| (b' '..=b'~').contains(b)) || utf8_is_printable(s)
}

/// Whether there was something to print
fn print_catalog(out: &mut Vec<u8>, j: &mut Journal) -> Result<bool> {
    let t = match sd_journal_get_catalog(j) {
        Err(Errno::ENOENT) => return Ok(false),
        r => r.map_err(|e| log_error_errno!(e, "Failed to find catalog entry"))?,
    };
    print_catalog_text(out, &t);
    Ok(true)
}

fn print_catalog_text(out: &mut Vec<u8>, t: &[u8]) {
    let is_text = |c: &u8| !WHITESPACE.as_bytes().contains(c);
    let start = t.iter().position(is_text).unwrap_or(t.len());
    let end = t.iter().rposition(is_text).map_or(start, |i| i + 1);

    let shade = glyph(Glyph::LightShade);
    let prefix = if is_locale_utf8() {
        format!("{shade}{shade}")
    } else {
        "--".to_owned()
    };
    let (grey, normal, green) = (ansi_grey(), ansi_normal(), ansi_green());
    put!(out, "{grey}{prefix} {normal}{green}");
    for (i, line) in t[start..end].split(|c| *c == b'\n').enumerate() {
        if i > 0 {
            put!(out, "{normal}\n{grey}{prefix}{normal} {green}");
        }
        out.extend(line);
    }
    put!(out, "{normal}\n");
}

fn url_from_catalog(j: &mut Journal) -> Result<Option<String>> {
    let t = match sd_journal_get_catalog(j) {
        Err(Errno::ENOENT) => return Ok(None),
        r => r.map_err(|e| log_error_errno!(e, "Failed to find catalog entry"))?,
    };
    // An address is ASCII only.
    let t = String::from_utf8_lossy(&t);
    let Some(weblink) = find_line_startswith(&t, "Documentation:") else {
        return Ok(None);
    };
    let weblink = weblink.trim_start_matches([' ', '\t']);
    let url = &weblink[..strcspn(weblink, WHITESPACE)];
    Ok(documentation_url_is_valid(url).then(|| url.to_owned()))
}

/// The value of a field, which stays where it is
struct Field {
    data: Data,
    prefix: usize,
}

impl Field {
    fn value(&self) -> &[u8] {
        &self.data[self.prefix..]
    }

    fn as_str(&self) -> Option<&str> {
        std::str::from_utf8(self.value()).ok()
    }
}

/// Keeps the entry's data if it is one of the wanted fields (which are named with the `=`). The last one wins.
fn parse_fieldv<const N: usize>(data: Data, names: &[&str; N], fields: &mut [Option<Field>; N]) {
    for (name, field) in names.iter().zip(fields) {
        if data.starts_with(name.as_bytes()) {
            *field = Some(Field {
                data,
                prefix: name.len(),
            });
            return;
        }
    }
}

/// `JOURNAL_FOREACH_DATA_RETVAL()`. The callback returns whether to go on.
fn foreach_data(j: &mut Journal, mut f: impl FnMut(Data) -> bool) -> Result {
    sd_journal_restart_data(j);
    while let Some(data) = sd_journal_enumerate_data(j)? {
        if !f(data) {
            break;
        }
    }
    Ok(())
}

fn shall_print(p: &[u8], flags: OutputFlags) -> bool {
    flags.contains(OutputFlags::SHOW_ALL) || (p.len() < PRINT_CHAR_THRESHOLD && is_printable(p))
}

/// Whether something was left out
#[allow(clippy::too_many_arguments)]
fn print_multiline(
    out: &mut Vec<u8>,
    prefix: usize,
    n_columns: usize,
    flags: OutputFlags,
    priority: i32,
    audit: bool,
    message: &[u8],
    highlight: Option<[usize; 2]>,
) -> bool {
    let mut color = LogColors::default();
    if flags.contains(OutputFlags::COLOR) {
        color = get_log_colors(priority);
        if audit && color.on.is_empty() {
            color.on = ansi_blue();
            color.off = ansi_normal();
        }
    }
    let LogColors {
        on,
        off,
        highlight: highlight_on,
    } = color;

    // A special case: make sure that we print a newline when the message is empty.
    if message.is_empty() {
        out.push(b'\n');
    }

    let mut ellipsized = false;
    let mut pos = 0;
    let mut line = 0;
    while pos < message.len() {
        let indent = if line > 0 { prefix } else { 0 };
        let end = message[pos..]
            .iter()
            .position(|b| *b == b'\n')
            .map_or(message.len(), |n| pos + n);
        let text = &message[pos..end];
        let len = text.len();

        // Whether this is the last line we show, although there are more: then the dots go to the end of
        // the line instead of somewhere in the middle, or nowhere at all.
        let tail_line = line + 1 == PRINT_LINE_THRESHOLD || end + 1 >= PRINT_CHAR_THRESHOLD;

        if flags.intersects(OutputFlags::FULL_WIDTH | OutputFlags::SHOW_ALL)
            || (prefix + len + 1 < n_columns && !tail_line)
        {
            out.extend(std::iter::repeat_n(b' ', indent));
            out.extend_from_slice(on.as_bytes());
            match highlight {
                Some([from, to]) if pos <= from && from < len => {
                    out.extend_from_slice(printf_str(&text[..from]));
                    out.extend_from_slice(highlight_on.as_bytes());
                    out.extend_from_slice(printf_str(&text[from..len.min(to)]));
                    if len > to {
                        out.extend_from_slice(on.as_bytes());
                        out.extend_from_slice(printf_str(&text[to..]));
                    }
                }
                _ => out.extend_from_slice(printf_str(text)),
            }
            out.extend_from_slice(off.as_bytes());
            out.push(b'\n');
            pos = end + 1;
            line += 1;
            continue;
        }

        ellipsized = true;
        if prefix < n_columns && n_columns - prefix >= 3 {
            out.extend(std::iter::repeat_n(b' ', indent));
            out.extend_from_slice(on.as_bytes());
            if n_columns - prefix > len + 3 {
                out.extend_from_slice(printf_str(text));
                out.extend_from_slice(b"...");
            } else {
                let e = std::str::from_utf8(text).ok().and_then(|t| {
                    ellipsize(t, n_columns - prefix, if tail_line { 100 } else { 90 })
                });
                out.extend_from_slice(printf_str(e.as_ref().map_or(text, |e| e.as_bytes())));
            }
            out.extend_from_slice(off.as_bytes());
            out.push(b'\n');
        } else {
            out.extend_from_slice(b"...\n");
        }

        if tail_line {
            break;
        }
        pos = end + 1;
        line += 1;
    }
    ellipsized
}

/// How many characters it wrote, `EINVAL` if there is no timestamp to show.
fn output_timestamp_monotonic(
    out: &mut Vec<u8>,
    mode: OutputMode,
    display_ts: &DualTimestamp,
    boot_id: Id128,
    previous_display_ts: &DualTimestamp,
    previous_boot_id: Id128,
) -> Result<usize> {
    if !valid_monotonic(display_ts.monotonic) {
        log_debug!("No valid monotonic timestamp available, skipping showing journal entry.");
        return Err(Errno::EINVAL);
    }

    let start = out.len();
    put!(
        out,
        "[{:>5}.{:06}",
        display_ts.monotonic / USEC_PER_SEC,
        display_ts.monotonic % USEC_PER_SEC
    );

    if mode == OutputMode::ShortDelta {
        let delta = if valid_monotonic(previous_display_ts.monotonic) && boot_id == previous_boot_id
        {
            Some((
                usec_sub_unsigned(display_ts.monotonic, previous_display_ts.monotonic),
                " ",
            ))
        } else if valid_realtime(display_ts.realtime)
            && valid_realtime(previous_display_ts.realtime)
        {
            Some((
                usec_sub_unsigned(display_ts.realtime, previous_display_ts.realtime),
                "*",
            ))
        } else {
            None
        };
        match delta {
            Some((d, reliable)) => {
                put!(
                    out,
                    " <{:>5}.{:06}{reliable}>",
                    d / USEC_PER_SEC,
                    d % USEC_PER_SEC
                );
            }
            None => put!(out, "{:16}", ""),
        }
    }

    out.push(b']');
    Ok(out.len() - start)
}

unsafe extern "C" {
    fn strftime(
        s: *mut libc::c_char,
        max: usize,
        format: *const libc::c_char,
        tm: *const libc::tm,
    ) -> usize;
}

fn output_timestamp_realtime(
    out: &mut Vec<u8>,
    mode: OutputMode,
    flags: OutputFlags,
    usec: Usec,
) -> Result<usize> {
    use OutputMode as M;

    if !valid_realtime(usec) {
        log_debug!("No valid realtime timestamp available, skipping showing journal entry.");
        return Err(Errno::EINVAL);
    }

    let start = out.len();
    let utc = flags.contains(OutputFlags::UTC);
    match mode {
        M::ShortFull | M::WithUnit => {
            let style = if utc {
                TimestampStyle::Utc
            } else {
                TimestampStyle::Pretty
            };
            let Some(t) = format_timestamp_style(usec, style) else {
                log_debug!("Failed to format timestamp ({usec}), skipping showing journal entry.");
                return Err(Errno::EINVAL);
            };
            out.extend_from_slice(t.as_bytes());
        }
        M::ShortUnix => put!(
            out,
            "{:>10}.{:06}",
            usec / USEC_PER_SEC,
            usec % USEC_PER_SEC
        ),
        M::Short | M::ShortPrecise | M::ShortIso | M::ShortIsoPrecise => {
            let iso = matches!(mode, M::ShortIso | M::ShortIsoPrecise);
            let precise = matches!(mode, M::ShortPrecise | M::ShortIsoPrecise);

            let mut buf = [0u8; 128];
            let calendar = match localtime_or_gmtime_usec(usec, utc) {
                Err(e) => {
                    log_debug_errno!(
                        e,
                        "Failed to convert timestamp to calendar time, generating fallback timestamp"
                    );
                    None
                }
                Ok(tm) => {
                    let format = if iso {
                        c"%Y-%m-%dT%H:%M:%S"
                    } else {
                        c"%b %d %H:%M:%S"
                    };
                    // SAFETY: the buffer is as long as said, the format is terminated and `tm` is valid.
                    let n = unsafe {
                        strftime(buf.as_mut_ptr().cast(), buf.len(), format.as_ptr(), &tm)
                    };
                    if n == 0 {
                        log_debug!(
                            "Failed to format calendar time, generating fallback timestamp."
                        );
                    }
                    (n > 0).then_some((tm, n))
                }
            };
            let Some((tm, n)) = calendar else {
                let xxx = match mode {
                    M::Short => "XXX XX XX:XX:XX",
                    M::ShortPrecise => "XXX XX XX:XX:XX.XXXXXX",
                    M::ShortIso => "XXXX-XX-XXTXX:XX:XX+XX:XX",
                    _ => "XXXX-XX-XXTXX:XX:XX.XXXXXX+XX:XX",
                };
                out.extend_from_slice(xxx.as_bytes());
                return Ok(xxx.len());
            };

            out.extend_from_slice(&buf[..n]);
            if precise {
                put!(out, ".{:06}", usec % USEC_PER_SEC);
            }
            if iso {
                let minutes = tm.tm_gmtoff / 60;
                put!(out, "{:+03}:{:02}", minutes / 60, (minutes % 60).abs());
            }
        }
        // Not a mode that shows a wallclock timestamp
        _ => return Err(Errno::EINVAL),
    }
    Ok(out.len() - start)
}

fn parse_timestamp_field(f: Option<&Field>) -> Option<Usec> {
    safe_atou64(f?.as_str()?).ok()
}

// _SOURCE_MONOTONIC_TIMESTAMP is in CLOCK_BOOTTIME, hence neither of the two functions below uses it to
// adjust the other timestamps.

fn parse_display_realtime(j: &mut Journal, source_realtime: Option<&Field>) -> Usec {
    match parse_timestamp_field(source_realtime) {
        Some(t) if valid_realtime(t) => t,
        _ => sd_journal_get_realtime_usec(j).unwrap_or(USEC_INFINITY),
    }
}

fn parse_display_timestamp(
    j: &mut Journal,
    source_realtime: Option<&Field>,
) -> (DualTimestamp, Id128) {
    let mut display = DualTimestamp {
        realtime: USEC_INFINITY,
        monotonic: USEC_INFINITY,
    };
    let mut boot_id = Id128::NULL;

    if let Ok(t) = sd_journal_get_realtime_usec(j) {
        display.realtime = t;
    }
    if let Ok((t, id)) = sd_journal_get_monotonic_usec(j) {
        display.monotonic = t;
        boot_id = id;
    }
    if let Some(source) = parse_timestamp_field(source_realtime).filter(|t| valid_realtime(*t)) {
        if display.realtime != USEC_INFINITY && display.monotonic != USEC_INFINITY {
            let monotonic = map_clock_usec_raw(display.monotonic, display.realtime, source);
            if monotonic != USEC_INFINITY {
                display.monotonic = monotonic;
            }
        }
        display.realtime = source;
    }
    (display, boot_id)
}

#[expect(
    clippy::too_many_lines,
    reason = "as long as the function of upstream that it mirrors"
)]
#[allow(clippy::too_many_arguments)]
fn output_short(
    out: &mut Vec<u8>,
    j: &mut Journal,
    mode: OutputMode,
    n_columns: usize,
    flags: OutputFlags,
    highlight: Option<[usize; 2]>,
    previous_display_ts: &mut DualTimestamp,
    previous_boot_id: &mut Id128,
) -> Result<bool> {
    // One more than what we are willing to print, so that what is longer is ellipsized, rather than cut
    // off without any indication.
    let unlimited = flags.intersects(OutputFlags::SHOW_ALL | OutputFlags::FULL_WIDTH);
    sd_journal_set_data_threshold(
        j,
        if unlimited {
            0
        } else {
            PRINT_CHAR_THRESHOLD + 1
        },
    );

    const NAMES: [&str; 13] = [
        "_PID=",
        "_COMM=",
        "MESSAGE=",
        "PRIORITY=",
        "_TRANSPORT=",
        "_HOSTNAME=",
        "SYSLOG_PID=",
        "SYSLOG_IDENTIFIER=",
        "CONFIG_FILE=",
        "_SYSTEMD_UNIT=",
        "_SYSTEMD_USER_UNIT=",
        "DOCUMENTATION=",
        "_SOURCE_REALTIME_TIMESTAMP=",
    ];
    let mut fields = [const { None }; 13];
    match foreach_data(j, |data| {
        parse_fieldv(data, &NAMES, &mut fields);
        true
    }) {
        Err(e) if is_corruption(e) => {
            log_debug_errno!(e, "Skipping message we can't read");
            return Ok(false);
        }
        r => r.map_err(|e| log_error_errno!(e, "Failed to get journal fields"))?,
    }
    let [
        pid,
        comm,
        message,
        priority,
        transport,
        hostname,
        fake_pid,
        identifier,
        config_file,
        unit,
        user_unit,
        documentation_url,
        realtime,
    ] = &fields;

    let Some(message) = message else {
        log_debug!("Skipping message without MESSAGE= field.");
        return Ok(false);
    };

    if !j.exclude_syslog_identifiers.is_empty()
        && let Some(id) = identifier
        && std::str::from_utf8(printf_str(id.value()))
            .is_ok_and(|id| j.exclude_syslog_identifiers.contains(id))
    {
        return Ok(false);
    }

    let mut message = Cow::Borrowed(message.value());
    let mut highlight_shifted = highlight.unwrap_or_default();
    if !flags.contains(OutputFlags::SHOW_ALL)
        && message.iter().any(|b| matches!(b, b'\t' | b'\r' | 0x1b))
    {
        message = Cow::Owned(strip_tab_ansi_bytes(&message, Some(&mut highlight_shifted)));
    }

    if flags.contains(OutputFlags::TRUNCATE_NEWLINE)
        && let Some(n) = message.iter().position(|b| matches!(b, b'\n' | b'\r' | 0))
    {
        match &mut message {
            Cow::Borrowed(m) => *m = &m[..n],
            Cow::Owned(m) => m.truncate(n),
        }
    }

    let p = match priority.as_ref().map(Field::value) {
        Some([c @ b'0'..=b'7']) => i32::from(c - b'0'),
        _ => LOG_INFO,
    };
    let audit = transport
        .as_ref()
        .is_some_and(|t| printf_str(t.value()) == b"audit");

    let monotonic = matches!(mode, OutputMode::ShortMonotonic | OutputMode::ShortDelta);
    let mut shown = (DualTimestamp::default(), Id128::NULL);
    let r = if monotonic {
        shown = parse_display_timestamp(j, realtime.as_ref());
        output_timestamp_monotonic(
            out,
            mode,
            &shown.0,
            shown.1,
            previous_display_ts,
            *previous_boot_id,
        )
    } else {
        let usec = parse_display_realtime(j, realtime.as_ref());
        output_timestamp_realtime(out, mode, flags, usec)
    };
    let mut n = match r {
        Err(Errno::EINVAL) => return Ok(false),
        r => r?,
    };

    let printable = |f: &Option<Field>| f.as_ref().is_some_and(|f| shall_print(f.value(), flags));
    let len = |f: &Option<Field>| f.as_ref().map_or(0, |f| f.value().len());
    let mut put_field = |before: &[u8], f: &Option<Field>, after: &[u8]| {
        out.extend_from_slice(before);
        out.extend_from_slice(f.as_ref().map_or(&[][..], |f| printf_str(f.value())));
        out.extend_from_slice(after);
    };

    if !flags.contains(OutputFlags::NO_HOSTNAME) && printable(hostname) {
        put_field(b" ", hostname, b"");
        n += len(hostname) + 1;
    }

    if mode == OutputMode::WithUnit && (printable(unit) || printable(user_unit)) {
        if unit.is_some() {
            put_field(b" ", unit, b"");
            n += len(unit) + 1;
        }
        if user_unit.is_some() {
            put_field(if unit.is_some() { b"/" } else { b" " }, user_unit, b"");
            // This is the length of the other one also upstream.
            n += len(unit) + 1;
        }
    } else if printable(identifier) {
        put_field(b" ", identifier, b"");
        n += len(identifier) + 1;
    } else if printable(comm) {
        put_field(b" ", comm, b"");
        n += len(comm) + 1;
    } else {
        put_field(b" unknown", &None, b"");
    }

    if printable(pid) {
        put_field(b"[", pid, b"]");
        n += len(pid) + 2;
    } else if printable(fake_pid) {
        put_field(b"[", fake_pid, b"]");
        n += len(fake_pid) + 2;
    }

    out.extend_from_slice(b": ");

    if urlify_enabled() {
        // A hyperlink to a documentation URL goes before the message. The message itself is not turned into
        // a link, since the whole screen might end up being links then, and since parts of it are highlighted.
        let mut c = None;
        if let Some(url) = documentation_url
            && shall_print(url.value(), flags)
        {
            c = url
                .as_str()
                .filter(|u| documentation_url_is_valid(u))
                .map(str::to_owned);
        }
        if c.is_none() {
            c = url_from_catalog(j).unwrap_or_default();
        }
        if let Some(c) = c {
            out.extend_from_slice(terminal_urlify(&c, glyph(Glyph::ExternalLink)).as_bytes());
            out.push(b' ');
        }
    }

    let mut ellipsized = false;
    if !flags.contains(OutputFlags::SHOW_ALL) && !is_printable(&message) {
        put!(out, "[{} blob data]\n", format_bytes(message.len() as u64));
    } else {
        // Turn the configuration file that the message starts with into a link, unless the highlighted part
        // overlaps with it.
        if let Some(config_file) = config_file.as_ref().and_then(Field::as_str)
            && let Some(rest) = message.strip_prefix(config_file.as_bytes())
            && matches!(rest.first(), None | Some(b':' | b' '))
            && (highlight.is_none()
                || highlight_shifted[0] == 0
                || highlight_shifted[0] > config_file.len())
            && let Ok(urlified) = terminal_urlify_path(config_file, None)
        {
            if highlight.is_some() {
                let shift = urlified.len() - config_file.len();
                highlight_shifted = highlight_shifted.map(|h| h + shift);
            }
            message = Cow::Owned([urlified.as_bytes(), rest].concat());
        }

        ellipsized = print_multiline(
            out,
            n + 2,
            n_columns,
            flags,
            p,
            audit,
            &message,
            Some(highlight_shifted),
        );
    }

    if flags.contains(OutputFlags::CATALOG) {
        let _ = print_catalog(out, j);
    }

    if monotonic {
        (*previous_display_ts, *previous_boot_id) = shown;
    }
    Ok(ellipsized)
}

fn get_display_realtime(j: &mut Journal) -> Result<Usec> {
    let mut fields = [const { None }; 2];
    foreach_data(j, |data| {
        parse_fieldv(
            data,
            &[
                "_SOURCE_REALTIME_TIMESTAMP=",
                "_SOURCE_MONOTONIC_TIMESTAMP=",
            ],
            &mut fields,
        );
        fields.iter().any(Option::is_none)
    })?;
    let t = parse_display_realtime(j, fields[0].as_ref());

    sd_journal_restart_data(j);
    sd_journal_restart_unique(j);
    sd_journal_restart_fields(j);
    Ok(t)
}

/// Splits at the `=`, `None` if this is not a valid field.
fn split_field(data: &[u8]) -> Option<(&str, &[u8])> {
    let Some(eq) = data.iter().position(|b| *b == b'=') else {
        log_debug!(
            "Encountered field without '=', assuming bad or partially written entry, leaving."
        );
        return None;
    };
    if !journal_field_valid(&data[..eq], true) {
        log_debug!("Encountered invalid field, assuming bad or partially written entry, leaving.");
        return None;
    }
    Some((std::str::from_utf8(&data[..eq]).ok()?, &data[eq + 1..]))
}

fn output_verbose(
    out: &mut Vec<u8>,
    j: &mut Journal,
    flags: OutputFlags,
    output_fields: Option<&IndexSet<String>>,
) -> Result<bool> {
    sd_journal_set_data_threshold(j, 0);

    let usec = match get_display_realtime(j) {
        Err(e) if is_corruption(e) => {
            log_debug_errno!(
                e,
                "Unable to read realtime timestamp from entry, assuming bad or partially written entry"
            );
            return Ok(false);
        }
        r => r.map_err(|e| log_error_errno!(e, "Failed to get journal fields"))?,
    };
    if !valid_realtime(usec) {
        sd_basic::log_error!("No valid realtime timestamp available");
        return Err(Errno::EINVAL);
    }

    let cursor = match sd_journal_get_cursor(j) {
        Err(Errno::EBADMSG) => {
            crate::log_debug_synthetic!(
                Errno::EBADMSG,
                "Unable to determine cursor for entry, assuming bad or partially written entry"
            );
            return Ok(false);
        }
        r => r.map_err(|e| log_error_errno!(e, "Failed to get cursor"))?,
    };

    let color = flags.contains(OutputFlags::COLOR);
    let colored = |f: fn() -> &'static str| if color { f() } else { "" };
    let style = if flags.contains(OutputFlags::UTC) {
        TimestampStyle::UsUtc
    } else {
        TimestampStyle::Us
    };
    match format_timestamp_style(usec, style) {
        Some(t) => put!(
            out,
            "{}{t}{}",
            colored(ansi_underline),
            colored(ansi_normal)
        ),
        None => out.extend_from_slice(b"(no timestamp)"),
    }
    put!(
        out,
        " {}[{cursor}]{}\n",
        colored(ansi_grey),
        colored(ansi_grey)
    );

    foreach_data(j, |data| {
        let Some((name, value)) = split_field(&data) else {
            return false;
        };
        if output_fields.is_some_and(|f| !f.contains(name)) {
            return true;
        }

        let (mut on, mut off) = ("", "");
        let mut urlified = None;
        if color {
            if name == "MESSAGE" {
                (on, off) = (ansi_highlight(), ansi_normal());
            } else if name == "CONFIG_FILE" {
                urlified = std::str::from_utf8(value)
                    .ok()
                    .and_then(|v| terminal_urlify_path(v, None).ok());
            } else if name.starts_with('_') {
                // Highlight trusted data as such.
                (on, off) = (ansi_green(), ansi_normal());
            }
        }

        put!(out, "    {on}{name}=");
        if flags.contains(OutputFlags::SHOW_ALL)
            || ((data.len() < PRINT_CHAR_THRESHOLD || flags.contains(OutputFlags::FULL_WIDTH))
                && is_printable(&data))
        {
            let value = urlified.as_ref().map_or(value, |u| u.as_bytes());
            print_multiline(
                out,
                4 + name.len() + 1,
                0,
                OutputFlags::FULL_WIDTH,
                0,
                false,
                value,
                None,
            );
            out.extend_from_slice(off.as_bytes());
        } else {
            put!(
                out,
                "[{} blob data]{off}\n",
                format_bytes(value.len() as u64)
            );
        }
        true
    })?;

    if flags.contains(OutputFlags::CATALOG) {
        let _ = print_catalog(out, j);
    }
    Ok(false)
}

/// What identifies an entry
struct EntryHeader {
    cursor: String,
    realtime: Usec,
    monotonic: Usec,
    boot_id: Id128,
    seqnum: u64,
    seqnum_id: Id128,
}

/// `None` if the entry is damaged. `read` is what the debug messages call the attempt.
fn entry_header(j: &mut Journal, read: &str) -> Result<Option<EntryHeader>> {
    fn get<T>(r: Result<T>, read: &str, what: &str, name: &str) -> Result<Option<T>> {
        match r {
            Ok(v) => Ok(Some(v)),
            Err(e) if e == Errno::EBADMSG || (name == "cursor" && is_corruption(e)) => {
                log_debug_errno!(
                    e,
                    "Unable to {read} {what} of entry, assuming bad or partially written entry"
                );
                Ok(None)
            }
            Err(e) => Err(log_error_errno!(e, "Failed to get {name}")),
        }
    }
    let Some(cursor) = get(sd_journal_get_cursor(j), "determine", "cursor", "cursor")? else {
        return Ok(None);
    };
    let Some(realtime) = get(
        sd_journal_get_realtime_usec(j),
        read,
        "realtime timestamp",
        "realtime timestamp",
    )?
    else {
        return Ok(None);
    };
    let Some((monotonic, boot_id)) = get(
        sd_journal_get_monotonic_usec(j),
        read,
        "monotonic timestamp",
        "monotonic timestamp",
    )?
    else {
        return Ok(None);
    };
    let Some((seqnum, seqnum_id)) =
        get(sd_journal_get_seqnum(j), read, "sequence number", "seqnum")?
    else {
        return Ok(None);
    };
    Ok(Some(EntryHeader {
        cursor,
        realtime,
        monotonic,
        boot_id,
        seqnum,
        seqnum_id,
    }))
}

fn output_export(
    out: &mut Vec<u8>,
    j: &mut Journal,
    output_fields: Option<&IndexSet<String>>,
) -> Result<bool> {
    sd_journal_set_data_threshold(j, 0);

    let Some(h) = entry_header(j, "read")? else {
        return Ok(false);
    };
    put!(
        out,
        "__CURSOR={}\n\
         __REALTIME_TIMESTAMP={}\n\
         __MONOTONIC_TIMESTAMP={}\n\
         __SEQNUM={}\n\
         __SEQNUM_ID={}\n\
         _BOOT_ID={}\n",
        h.cursor,
        h.realtime,
        h.monotonic,
        h.seqnum,
        h.seqnum_id,
        h.boot_id
    );

    let r = foreach_data(j, |data| {
        // The boot ID is part of the header above.
        if data.starts_with(b"_BOOT_ID=") {
            return true;
        }
        let Some((name, value)) = split_field(&data) else {
            return false;
        };
        if output_fields.is_some_and(|f| !f.contains(name)) {
            return true;
        }

        if data.iter().all(|b| (b' '..=b'~').contains(b))
            || utf8_is_printable_newline(&data[..], false)
        {
            out.extend_from_slice(&data);
        } else {
            out.extend_from_slice(name.as_bytes());
            out.push(b'\n');
            out.extend_from_slice(&(value.len() as u64).to_le_bytes());
            out.extend_from_slice(value);
        }
        out.push(b'\n');
        true
    });
    match r {
        Err(e) if is_corruption(e) => {
            log_debug_errno!(e, "Skipping message we can't read");
            return Ok(false);
        }
        r => r?,
    }

    out.push(b'\n');
    Ok(false)
}

pub fn json_escape(f: &mut impl Write, p: &[u8], flags: OutputFlags) -> Result {
    let mut out = Vec::with_capacity(p.len() + 2);
    if (flags.contains(OutputFlags::SKIP_UNPRINTABLE) && !is_printable(p))
        || (!flags.contains(OutputFlags::SHOW_ALL) && p.len() >= JSON_THRESHOLD)
    {
        out.extend_from_slice(b"null");
    } else if !flags.contains(OutputFlags::SHOW_ALL) && !is_printable(p) {
        out.extend_from_slice(b"[ ");
        for (i, b) in p.iter().enumerate() {
            put!(out, "{}{b}", if i > 0 { ", " } else { "" });
        }
        out.extend_from_slice(b" ]");
    } else {
        out.push(b'"');
        for b in p {
            match b {
                b'"' | b'\\' => out.extend([b'\\', *b]),
                b'\n' => out.extend_from_slice(b"\\n"),
                0..b' ' => put!(out, "\\u{b:04x}"),
                _ => out.push(*b),
            }
        }
        out.push(b'"');
    }
    f.write_all(&out).map_err(|e| sd_basic::errno::errno_of(&e))
}

fn update_json_data(
    h: &mut IndexMap<String, Vec<Value>>,
    flags: OutputFlags,
    name: &str,
    value: &[u8],
) {
    let v = if !flags.contains(OutputFlags::SHOW_ALL)
        && name.len() + 1 + value.len() >= JSON_THRESHOLD
    {
        Value::NULL
    } else {
        match std::str::from_utf8(value) {
            Ok(s) if is_printable(value) => s.into(),
            _ if flags.contains(OutputFlags::SKIP_UNPRINTABLE) => Value::NULL,
            _ => byte_array(value),
        }
    };
    match h.get_mut(name) {
        Some(values) => values.push(v),
        None => {
            h.insert(name.to_owned(), vec![v]);
        }
    }
}

fn update_json_data_split(
    h: &mut IndexMap<String, Vec<Value>>,
    flags: OutputFlags,
    output_fields: Option<&IndexSet<String>>,
    data: &[u8],
) {
    if data.starts_with(b"_BOOT_ID=") {
        return;
    }
    let Some(eq) = data.iter().take(JSON_THRESHOLD).position(|b| *b == b'=') else {
        return;
    };
    let Some(name) = std::str::from_utf8(&data[..eq])
        .ok()
        .filter(|n| journal_field_valid(n.as_bytes(), true))
    else {
        log_debug!(
            "Encountered invalid field, assuming bad or incompletely written field, leaving."
        );
        return;
    };
    if output_fields.is_some_and(|f| !f.contains(name)) {
        return;
    }
    update_json_data(h, flags, name, &data[eq + 1..]);
}

/// `None` if the entry is damaged.
pub fn journal_entry_to_json(
    j: &mut Journal,
    flags: OutputFlags,
    output_fields: Option<&IndexSet<String>>,
) -> Result<Option<Value>> {
    sd_journal_set_data_threshold(
        j,
        if flags.contains(OutputFlags::SHOW_ALL) {
            0
        } else {
            JSON_THRESHOLD
        },
    );

    let Some(header) = entry_header(j, "determine")? else {
        return Ok(None);
    };

    let mut h = IndexMap::new();
    for (name, value) in [
        ("__CURSOR", header.cursor),
        ("__REALTIME_TIMESTAMP", header.realtime.to_string()),
        ("__MONOTONIC_TIMESTAMP", header.monotonic.to_string()),
        ("_BOOT_ID", header.boot_id.to_string()),
        ("__SEQNUM", header.seqnum.to_string()),
        ("__SEQNUM_ID", header.seqnum_id.to_string()),
    ] {
        update_json_data(&mut h, flags, name, value.as_bytes());
    }

    loop {
        match sd_journal_enumerate_data(j) {
            Err(e) if is_corruption(e) => {
                log_debug_errno!(e, "Skipping message we can't read");
                return Ok(None);
            }
            Err(e) => return Err(log_error_errno!(e, "Failed to read journal")),
            Ok(None) => break,
            Ok(Some(data)) => update_json_data_split(&mut h, flags, output_fields, &data),
        }
    }

    let object: Map<String, Value> = h
        .into_iter()
        .map(|(name, mut values)| {
            let value = if values.len() == 1 {
                values.remove(0)
            } else {
                Value::from(values)
            };
            (name, value)
        })
        .collect();
    Ok(Some(Value::from(object)))
}

fn output_json(
    out: &mut Vec<u8>,
    j: &mut Journal,
    mode: OutputMode,
    flags: OutputFlags,
    output_fields: Option<&IndexSet<String>>,
) -> Result<bool> {
    let Some(object) = journal_entry_to_json(j, flags, output_fields)? else {
        return Ok(false);
    };
    let mut format = mode.to_json_format_flags();
    if flags.contains(OutputFlags::COLOR) {
        format |= FormatFlags::COLOR;
    }
    dump(Some(&object), format, out)?;
    Ok(false)
}

fn output_cat_field(
    out: &mut Vec<u8>,
    j: &mut Journal,
    flags: OutputFlags,
    prio: i32,
    field: &str,
    highlight: Option<[usize; 2]>,
) -> Result {
    let color = flags.contains(OutputFlags::COLOR);
    let data = match sd_journal_get_data(j, field) {
        Err(e) if is_corruption(e) => {
            log_debug_errno!(e, "Skipping message we can't read");
            return Ok(());
        }
        // An entry without the requested field
        Err(Errno::ENOENT) => return Ok(()),
        r => r.map_err(|e| log_error_errno!(e, "Failed to get data"))?,
    };
    let value = &data[field.len() + 1..];

    if color {
        let LogColors {
            on,
            off,
            highlight: highlight_on,
        } = get_log_colors(prio);
        out.extend_from_slice(on.as_bytes());
        match highlight {
            Some([from, to]) => {
                out.extend_from_slice(&value[..from]);
                out.extend_from_slice(highlight_on.as_bytes());
                out.extend_from_slice(&value[from..to]);
                out.extend_from_slice(on.as_bytes());
                out.extend_from_slice(&value[to..]);
            }
            None => out.extend_from_slice(value),
        }
        out.extend_from_slice(off.as_bytes());
    } else {
        out.extend_from_slice(value);
    }
    out.push(b'\n');
    Ok(())
}

fn output_cat(
    out: &mut Vec<u8>,
    j: &mut Journal,
    flags: OutputFlags,
    output_fields: Option<&IndexSet<String>>,
    highlight: Option<[usize; 2]>,
) -> Result<bool> {
    sd_journal_set_data_threshold(j, 0);

    let mut prio = LOG_INFO;
    if flags.contains(OutputFlags::COLOR) {
        match sd_journal_get_data(j, "PRIORITY") {
            Ok(data) => {
                if let Some([c @ b'0'..=b'7']) = data.strip_prefix(b"PRIORITY=") {
                    prio = i32::from(c - b'0');
                }
            }
            Err(e) if is_corruption(e) => {
                log_debug_errno!(e, "Skipping message we can't read");
                return Ok(false);
            }
            Err(Errno::ENOENT) => {}
            Err(e) => return Err(log_error_errno!(e, "Failed to get data")),
        }
    }

    match output_fields.filter(|f| !f.is_empty()) {
        None => output_cat_field(out, j, flags, prio, "MESSAGE", highlight)?,
        Some(fields) => {
            for field in fields {
                output_cat_field(
                    out,
                    j,
                    flags,
                    prio,
                    field,
                    highlight.filter(|_| field == "MESSAGE"),
                )?;
            }
        }
    }
    Ok(false)
}

/// Whether something was left out of the entry, which `ellipsized` also collects. 0 columns means those of
/// the terminal. The previous timestamp and boot ID are for the modes that show differences, and updated.
#[allow(clippy::too_many_arguments)]
pub fn show_journal_entry(
    f: &mut impl Write,
    j: &mut Journal,
    mode: OutputMode,
    n_columns: u32,
    flags: OutputFlags,
    output_fields: Option<&IndexSet<String>>,
    highlight: Option<[usize; 2]>,
    ellipsized: &mut bool,
    previous_display_ts: &mut DualTimestamp,
    previous_boot_id: &mut Id128,
) -> Result<bool> {
    use OutputMode as M;

    let n_columns = if n_columns == 0 { columns() } else { n_columns } as usize;
    let mut out = Vec::with_capacity(512);
    let r = match mode {
        M::Verbose => output_verbose(&mut out, j, flags, output_fields),
        M::Export => output_export(&mut out, j, output_fields),
        M::Json | M::JsonPretty | M::JsonSse | M::JsonSeq => {
            output_json(&mut out, j, mode, flags, output_fields)
        }
        M::Cat => output_cat(&mut out, j, flags, output_fields, highlight),
        M::Short
        | M::ShortIso
        | M::ShortIsoPrecise
        | M::ShortPrecise
        | M::ShortMonotonic
        | M::ShortDelta
        | M::ShortUnix
        | M::ShortFull
        | M::WithUnit => output_short(
            &mut out,
            j,
            mode,
            n_columns,
            flags,
            highlight,
            previous_display_ts,
            previous_boot_id,
        ),
    };
    // Like stdio: whoever cares about errors checks them when flushing.
    let _ = f.write_all(&out);

    *ellipsized |= r == Ok(true);
    r
}

fn maybe_print_begin_newline(f: &mut impl Write, flags: &mut OutputFlags) {
    if flags.contains(OutputFlags::BEGIN_NEWLINE) {
        let _ = f.write_all(b"\n");
        flags.remove(OutputFlags::BEGIN_NEWLINE);
    }
}

/// The last `how_many` entries (`u32::MAX`: all from the current position on), without those before
/// `not_before` in CLOCK_MONOTONIC if that is not 0.
#[allow(clippy::too_many_arguments)]
pub fn show_journal(
    f: &mut impl Write,
    j: &mut Journal,
    mode: OutputMode,
    n_columns: u32,
    not_before: Usec,
    how_many: u32,
    mut flags: OutputFlags,
    ellipsized: &mut bool,
) -> Result {
    let warn_cutoff = flags.contains(OutputFlags::WARN_CUTOFF);
    let mut previous_display_ts = DualTimestamp::default();
    let mut previous_boot_id = Id128::NULL;
    let mut line = 0;

    let mut need_seek = how_many == u32::MAX;
    let mut found = false;
    if !need_seek {
        sd_journal_seek_tail(j).map_err(|e| log_error_errno!(e, "Failed to seek to tail"))?;
        found = sd_journal_previous_skip(j, how_many.into())
            .map_err(|e| log_error_errno!(e, "Failed to skip previous"))?
            > 0;
    }

    loop {
        if need_seek {
            found = match sd_journal_next(j) {
                Err(Errno::EBADMSG) => {
                    sd_basic::log_debug_errno_field!(
                        Errno::EBADMSG,
                        "Bad or partially written entry, leaving."
                    );
                    break;
                }
                r => r.map_err(|e| log_error_errno!(e, "Failed to iterate through journal"))?,
            };
        }
        if !found {
            break;
        }
        need_seek = true;

        if not_before > 0 {
            let of_this_boot = sd_journal_get_monotonic_usec(j)
                .and_then(|(usec, id)| Ok((usec, id == sd_id128_get_boot()?)));
            let (usec, this_boot) =
                of_this_boot.map_err(|e| log_error_errno!(e, "Failed to get journal time"))?;
            if !this_boot || usec < not_before {
                continue;
            }
        }

        line += 1;
        maybe_print_begin_newline(f, &mut flags);
        show_journal_entry(
            f,
            j,
            mode,
            n_columns,
            flags,
            None,
            None,
            ellipsized,
            &mut previous_display_ts,
            &mut previous_boot_id,
        )?;
    }

    if warn_cutoff && line < how_many && not_before > 0 {
        let boot_id =
            sd_id128_get_boot().map_err(|e| log_error_errno!(e, "Failed to get boot id"))?;
        let cutoff = sd_journal_get_cutoff_monotonic_usec(j, boot_id)
            .map_err(|e| log_error_errno!(e, "Failed to get journal cutoff time"))?;

        if cutoff.is_some_and(|(from, _)| not_before < from) {
            maybe_print_begin_newline(f, &mut flags);

            // If we logged something and no permission error happened, then we can reliably emit the warning
            // about rotation. If we didn't log anything and access errors happened, hint at permissions.
            // Otherwise the message is generic, since we can't diagnose the issue.
            let noaccess = journal_access_blocked(j);
            let _ = f.write_all(if line == 0 && noaccess {
                &b"Warning: some journal files were not opened due to insufficient permissions.\n"[..]
            } else if !noaccess {
                b"Notice: journal has been rotated since unit was started, output may be incomplete.\n"
            } else {
                b"Warning: journal has been rotated since unit was started and some journal \
                  files were not opened due to insufficient permissions, output may be incomplete.\n"
            });
        }
    }
    Ok(())
}

pub fn add_matches_for_invocation_id(j: &mut Journal, id: Id128) -> Result {
    let id = id.to_string();

    // Messages from the service itself
    journal_add_match_pair(j, "_SYSTEMD_INVOCATION_ID", &id)?;

    // Messages from authorized daemons about this service
    sd_journal_add_disjunction(j)?;
    journal_add_match_pair(j, "OBJECT_SYSTEMD_INVOCATION_ID", &id)?;

    // Messages from the system service manager (PID 1) about this service
    sd_journal_add_disjunction(j)?;
    journal_add_match_pair(j, "INVOCATION_ID", &id)?;

    // Messages from the user service manager about this service
    sd_journal_add_disjunction(j)?;
    journal_add_match_pair(j, "USER_INVOCATION_ID", &id)
}

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct MatchUnitFlag: u32 {
        const SLICE = 1 << 0;
        const COREDUMP = 1 << 1;
        const COREDUMP_UID = 1 << 2;
    }
}

fn add_matches_for_coredump_uid(j: &mut Journal, flags: MatchUnitFlag) -> Result {
    static CACHED_UID: AtomicU32 = AtomicU32::new(0);

    if !flags.contains(MatchUnitFlag::COREDUMP_UID) {
        return Ok(());
    }

    let mut uid = CACHED_UID.load(Ordering::Relaxed);
    if uid == 0 {
        uid = match get_user_creds_uid("systemd-coredump", UserCredsFlags::empty()) {
            Err(e) => {
                log_debug_errno!(e, "Failed to resolve systemd-coredump user, ignoring");
                UID_INVALID
            }
            Ok((_, 0)) => UID_INVALID,
            Ok((_, uid)) => uid,
        };
        CACHED_UID.store(uid, Ordering::Relaxed);
    }
    if !uid_is_valid(uid) {
        return Ok(());
    }

    sd_journal_add_match(j, format!("_UID={uid}").as_bytes())?;
    // For systemd-coredump from before it got a user of its own
    sd_journal_add_match(j, b"_UID=0")
}

pub fn add_matches_for_unit_full(j: &mut Journal, flags: MatchUnitFlag, unit: &str) -> Result {
    // Messages from the service itself
    journal_add_match_pair(j, "_SYSTEMD_UNIT", unit)?;

    // Messages from PID 1 about this service. The match is on init.scope rather than on _PID=1, as messages
    // from the helper processes that PID 1 forks off count too.
    sd_journal_add_disjunction(j)?;
    sd_journal_add_match(j, b"_SYSTEMD_CGROUP=/init.scope")?;
    journal_add_match_pair(j, "UNIT", unit)?;

    // Messages from authorized daemons about this service
    sd_journal_add_disjunction(j)?;
    sd_journal_add_match(j, b"_UID=0")?;
    journal_add_match_pair(j, "OBJECT_SYSTEMD_UNIT", unit)?;

    if flags.contains(MatchUnitFlag::COREDUMP) {
        sd_journal_add_disjunction(j)?;
        sd_journal_add_match(j, format!("MESSAGE_ID={SD_MESSAGE_COREDUMP}").as_bytes())?;
        add_matches_for_coredump_uid(j, flags)?;
        journal_add_match_pair(j, "COREDUMP_UNIT", unit)?;
    }

    if flags.contains(MatchUnitFlag::SLICE) && unit.ends_with(".slice") {
        sd_journal_add_disjunction(j)?;
        journal_add_match_pair(j, "_SYSTEMD_SLICE", unit)?;
    }
    Ok(())
}

pub fn add_matches_for_unit(j: &mut Journal, unit: &str) -> Result {
    add_matches_for_unit_full(j, MatchUnitFlag::all(), unit)
}

/// `UID_INVALID` stands for ourselves.
pub fn add_matches_for_user_unit_full(
    j: &mut Journal,
    flags: MatchUnitFlag,
    uid: libc::uid_t,
    unit: &str,
) -> Result {
    let uid = if uid == UID_INVALID {
        nix::unistd::getuid().as_raw()
    } else {
        uid
    };
    let uid = format!("_UID={uid}").into_bytes();

    // Messages from the user service itself
    journal_add_match_pair(j, "_SYSTEMD_USER_UNIT", unit)?;
    sd_journal_add_match(j, &uid)?;

    // Messages from the service manager about this service
    sd_journal_add_disjunction(j)?;
    journal_add_match_pair(j, "USER_UNIT", unit)?;
    sd_journal_add_match(j, &uid)?;

    // Messages from authorized daemons about this service
    sd_journal_add_disjunction(j)?;
    journal_add_match_pair(j, "OBJECT_SYSTEMD_USER_UNIT", unit)?;
    sd_journal_add_match(j, &uid)?;
    sd_journal_add_match(j, b"_UID=0")?;

    if flags.contains(MatchUnitFlag::COREDUMP) {
        sd_journal_add_disjunction(j)?;
        journal_add_match_pair(j, "COREDUMP_USER_UNIT", unit)?;
        sd_journal_add_match(j, &uid)?;
        sd_journal_add_match(j, b"_UID=0")?;
    }

    if flags.contains(MatchUnitFlag::SLICE) && unit.ends_with(".slice") {
        sd_journal_add_disjunction(j)?;
        journal_add_match_pair(j, "_SYSTEMD_USER_SLICE", unit)?;
        sd_journal_add_match(j, &uid)?;
    }
    Ok(())
}

pub fn add_matches_for_user_unit(j: &mut Journal, unit: &str) -> Result {
    add_matches_for_user_unit_full(j, MatchUnitFlag::all(), UID_INVALID, unit)
}

/// The null ID stands for the current boot.
pub fn add_match_boot_id(j: &mut Journal, id: Id128) -> Result {
    let id = if id.is_null() {
        sd_id128_get_boot().map_err(|e| log_error_errno!(e, "Failed to get boot ID"))?
    } else {
        id
    };
    journal_add_match_pair(j, "_BOOT_ID", &id.to_string())
        .map_err(|e| log_error_errno!(e, "Failed to add match"))
}

/// The boot ID of a local container, or of ourselves. In C this is part of `id128-util.c`.
pub fn id128_get_boot_for_machine(machine: Option<&str>) -> Result<Id128> {
    use NamespaceSelection as S;
    use nix::sys::socket::{AddressFamily, MsgFlags, SockFlag, SockType, recv, send, socketpair};

    let Some(machine) = machine.filter(|m| !m.is_empty()) else {
        return sd_id128_get_boot();
    };

    let pid = container_get_leader(RuntimeScope::System, machine)?;
    let ns = namespace_open(pid, S::PIDNS | S::MNTNS | S::ROOT)?;
    let (ours, theirs) = socketpair(
        AddressFamily::Unix,
        SockType::Datagram,
        None,
        SockFlag::empty(),
    )?;

    let flags = ForkFlags::RESET_SIGNALS | ForkFlags::DEATHSIG_SIGKILL;
    let child = match namespace_fork("(sd-bootidns)", "(sd-bootid)", flags, ns.borrow())? {
        ForkResult::Child(_) => {
            let sent = id128_get_boot()
                .and_then(|id| {
                    send(
                        theirs.as_fd().as_raw_fd(),
                        &id.bytes,
                        MsgFlags::MSG_NOSIGNAL,
                    )
                })
                .is_ok_and(|n| n == Id128::NULL.bytes.len());
            // SAFETY: a forked child must not run the exit handlers of its parent.
            unsafe { libc::_exit(if sent { 0 } else { 1 }) }
        }
        ForkResult::Parent(child) => child,
    };
    drop(theirs);

    if pidref_wait_for_terminate_and_check(Some("(sd-bootidns)"), &child, WaitFlags::empty())? != 0
    {
        return Err(Errno::EIO);
    }

    let mut id = Id128::NULL;
    if recv(ours.as_raw_fd(), &mut id.bytes, MsgFlags::empty()) != Ok(id.bytes.len())
        || id.is_null()
    {
        return Err(Errno::EIO);
    }
    Ok(id)
}

pub fn add_match_this_boot(j: &mut Journal, machine: Option<&str>) -> Result {
    let machine = machine.filter(|m| !m.is_empty());
    let boot_id = id128_get_boot_for_machine(machine).map_err(|e| {
        let (of, name) = machine.map_or(("", ""), |m| (" of container ", m));
        log_error_errno!(e, "Failed to get boot ID{of}{name}")
    })?;

    add_match_boot_id(j, boot_id)?;
    sd_journal_add_conjunction(j).map_err(|e| log_error_errno!(e, "Failed to add conjunction"))
}

/// The part of the journal that `systemctl status` shows, see [`show_journal`].
#[allow(clippy::too_many_arguments)]
pub fn show_journal_by_unit(
    f: &mut impl Write,
    unit: &str,
    log_namespace: Option<&str>,
    mode: OutputMode,
    n_columns: u32,
    not_before: Usec,
    how_many: u32,
    flags: OutputFlags,
    journal_open_flags: JournalFlags,
    system_unit: bool,
    ellipsized: &mut bool,
) -> Result {
    if how_many == 0 {
        return Ok(());
    }

    let mut j = sd_journal_open_namespace(
        log_namespace,
        journal_open_flags
            | JournalFlags::INCLUDE_DEFAULT_NAMESPACE
            | JournalFlags::ASSUME_IMMUTABLE,
    )
    .map_err(|e| log_error_errno!(e, "Failed to open journal"))?;

    if system_unit {
        add_matches_for_unit(&mut j, unit)
    } else {
        add_matches_for_user_unit(&mut j, unit)
    }
    .map_err(|e| log_error_errno!(e, "Failed to add unit matches"))?;

    sd_journal_add_conjunction(&mut j)
        .map_err(|e| log_error_errno!(e, "Failed to add conjunction"))?;

    add_match_this_boot(&mut j, None)?;

    if log_enabled(LOG_DEBUG) {
        log_debug!("Journal filter: {}", journal_make_match_string(&j));
    }

    show_journal(
        f, &mut j, mode, n_columns, not_before, how_many, flags, ellipsized,
    )
}

/// `ENOENT` if there is no such field, `EINVAL` if it is not an ID. The ID can be null.
fn journal_get_id128(j: &mut Journal, field: &str) -> Result<Id128> {
    let data = sd_journal_get_data(j, field)?;
    let value = &data[field.len() + 1..];
    if value.len() > Id128::UUID_STRING_LEN + 1 {
        return Err(Errno::EINVAL);
    }
    sd_id128_from_string(
        std::str::from_utf8(printf_str(value))
            .ok()
            .ok_or(Errno::EINVAL)?,
    )
}

/// The null ID if the entry has none.
fn journal_get_invocation_id(j: &mut Journal) -> Result<Id128> {
    for field in [
        "_SYSTEMD_INVOCATION_ID",       // from the cgroup of the sender
        "OBJECT_SYSTEMD_INVOCATION_ID", // added by journald
        "INVOCATION_ID",                // by the system service manager (PID 1)
        "USER_INVOCATION_ID",           // by the user service manager
    ] {
        match journal_get_id128(j, field) {
            Ok(id) if id.is_null() => {}
            Err(Errno::ENOENT | Errno::EINVAL | Errno::EBADMSG | Errno::EADDRNOTAVAIL) => {}
            r => return r,
        }
    }
    Ok(Id128::NULL)
}

/// A boot or an invocation
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LogId {
    pub id: Id128,
    pub first_usec: Usec,
    pub last_usec: Usec,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LogIdType {
    BootId,
    SystemUnitInvocationId,
    UserUnitInvocationId,
}

fn log_id_type_to_string(t: LogIdType) -> &'static str {
    match t {
        LogIdType::BootId => "boot ID",
        LogIdType::SystemUnitInvocationId => "system unit invocation ID",
        LogIdType::UserUnitInvocationId => "user unit invocation ID",
    }
}

fn set_matches_for_discover_id(
    j: &mut Journal,
    type_: LogIdType,
    boot_id: Id128,
    unit: Option<&str>,
    id: Id128,
) -> Result {
    sd_journal_flush_matches(j);

    if type_ == LogIdType::BootId {
        return if id.is_null() {
            Ok(())
        } else {
            add_match_boot_id(j, id)
        };
    }

    if !boot_id.is_null() {
        add_match_boot_id(j, boot_id)?;
        sd_journal_add_conjunction(j)?;
    }

    if !id.is_null() {
        return add_matches_for_invocation_id(j, id);
    }

    let unit = unit.ok_or(Errno::EINVAL)?;
    if type_ == LogIdType::SystemUnitInvocationId {
        add_matches_for_unit_full(j, MatchUnitFlag::empty(), unit)
    } else {
        add_matches_for_user_unit_full(j, MatchUnitFlag::empty(), UID_INVALID, unit)
    }
}

fn seek_end(j: &mut Journal, tail: bool) -> Result {
    if tail {
        sd_journal_seek_tail(j)
    } else {
        sd_journal_seek_head(j)
    }
}

/// The next boot or invocation in the given direction, `None` at the end of the journal. `boot_id` restricts
/// the search for invocations (of `unit`) to a boot unless it is null.
///
/// The journal has to be on the last entry of the previous one, in the direction we are going, so that the
/// next step leads to a different one. From there we jump to its other end with the help of a match.
pub fn discover_next_id(
    j: &mut Journal,
    type_: LogIdType,
    boot_id: Id128,
    unit: Option<&str>,
    previous_id: Id128,
    advance_older: bool,
) -> Result<Option<LogId>> {
    let mut broken_ids = Vec::new();

    // Without a match for the previous ID, as that would keep us from getting anywhere else.
    set_matches_for_discover_id(j, type_, boot_id, unit, Id128::NULL)?;

    loop {
        if !sd_journal_step_one(j, !advance_older)? {
            sd_journal_flush_matches(j);
            return Ok(None);
        }

        let id = if type_ == LogIdType::BootId {
            sd_journal_get_monotonic_usec(j)?.1
        } else {
            journal_get_invocation_id(j)?
        };

        // Normally the first step leads to a different ID, as we are on the last entry of the previous one.
        // But the entry arrays per field may be less complete than the main one, and thus lead to an entry
        // which is not really the last one. So they are only trusted for speeding things up.
        if id.is_null() || id == previous_id || broken_ids.contains(&id) {
            continue;
        }

        // A new ID. Check that there are entries that match it.
        set_matches_for_discover_id(j, type_, boot_id, unit, id)?;

        // Going to the end where we are already looks redundant, but it is not if the journal is damaged,
        // especially if it is truncated. See https://github.com/systemd/systemd/pull/29334#issuecomment-1736567951
        seek_end(j, advance_older)?;
        if sd_journal_step_one(j, false)? {
            let near = sd_journal_get_realtime_usec(j)?;

            seek_end(j, !advance_older)?;
            if sd_journal_step_one(j, false)? {
                let far = sd_journal_get_realtime_usec(j)?;
                sd_journal_flush_matches(j);
                let (first_usec, last_usec) = if advance_older {
                    (far, near)
                } else {
                    (near, far)
                };
                return Ok(Some(LogId {
                    id,
                    first_usec,
                    last_usec,
                }));
            }
            log_unreadable(type_, id, "last");
        } else {
            log_unreadable(type_, id, "first");
        }

        broken_ids.push(id);

        // Back to the previous position.
        set_matches_for_discover_id(j, type_, boot_id, unit, previous_id)?;
        seek_end(j, !advance_older)?;
        if !sd_journal_step_one(j, false)? {
            log_debug!(
                "Whoopsie! Cannot seek to the last entry of {} {previous_id}.",
                log_id_type_to_string(type_)
            );
            return Err(Errno::ENODATA);
        }
        sd_journal_flush_matches(j);
    }
}

fn log_unreadable(type_: LogIdType, id: Id128, which: &str) {
    let what = log_id_type_to_string(type_);
    log_debug!(
        "Whoopsie! We found a {what} {id} but can't read its {which} entry. \
         The journal seems to be corrupted. Ignoring the {what}."
    );
}

/// The ID that is `offset` away from `previous_id`, or from the end of the journal if that is null: 0 is the
/// last one then, and 1 the first one. `None` if there is none.
pub fn journal_find_log_id(
    j: &mut Journal,
    type_: LogIdType,
    boot_id: Id128,
    unit: Option<&str>,
    mut previous_id: Id128,
    offset: i32,
) -> Result<Option<Id128>> {
    let advance_older = offset <= 0;

    set_matches_for_discover_id(j, type_, boot_id, unit, previous_id)?;

    let mut off = if previous_id.is_null() {
        seek_end(j, advance_older)?;
        if advance_older { 0 } else { 1 }
    } else {
        seek_end(j, !advance_older)?;
        if !sd_journal_step_one(j, advance_older)? {
            sd_journal_flush_matches(j);
            return Ok(None);
        }
        if offset == 0 {
            sd_journal_flush_matches(j);
            return Ok(Some(previous_id));
        }
        if advance_older { -1 } else { 1 }
    };

    // Now we are at the newest or oldest entry of the reference ID, or of the whole journal, and the next step
    // leads to the next ID.
    loop {
        let Some(id) = discover_next_id(j, type_, boot_id, unit, previous_id, advance_older)?
        else {
            return Ok(None);
        };
        previous_id = id.id;
        log_debug!(
            "Found {} {previous_id} by offset {off}.",
            log_id_type_to_string(type_)
        );

        if off == offset {
            return Ok(Some(previous_id));
        }
        off += if advance_older { -1 } else { 1 };
    }
}

pub fn journal_find_boot(j: &mut Journal, id: Id128, offset: i32) -> Result<Option<Id128>> {
    journal_find_log_id(j, LogIdType::BootId, Id128::NULL, None, id, offset)
}

/// At most `max_ids` (`usize::MAX`: all), the newest one first if `advance_older`.
pub fn journal_get_log_ids(
    j: &mut Journal,
    type_: LogIdType,
    boot_id: Id128,
    unit: Option<&str>,
    advance_older: bool,
    max_ids: usize,
) -> Result<Vec<LogId>> {
    let mut ids: Vec<LogId> = Vec::new();
    let mut previous_id = Id128::NULL;

    sd_journal_flush_matches(j);
    seek_end(j, advance_older)?;

    while ids.len() < max_ids {
        let Some(id) = discover_next_id(j, type_, boot_id, unit, previous_id, advance_older)?
        else {
            break;
        };
        previous_id = id.id;

        // Something is wrong with the journal files, and going on could mean to go around in circles.
        if ids.iter().any(|i| i.id == id.id) {
            break;
        }
        ids.push(id);
    }
    Ok(ids)
}

pub fn journal_get_boots(
    j: &mut Journal,
    advance_older: bool,
    max_ids: usize,
) -> Result<Vec<LogId>> {
    journal_get_log_ids(
        j,
        LogIdType::BootId,
        Id128::NULL,
        None,
        advance_older,
        max_ids,
    )
}

/// To be called before opening journals for reading.
pub fn journal_browse_prepare() {
    // There may be many journal files.
    let _ = rlimit_nofile_bump(Some(HIGH_RLIMIT_NOFILE));
    sigbus_install();
}

#[cfg(test)]
#[path = "tests/logs_show.rs"]
mod tests;
