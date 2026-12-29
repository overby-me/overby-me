//! `src/boot/efi-log.c`: messages on the console.
//!
//! - `log_error!("...")` and its siblings are a text only.
//! - `log_error_status!(status, "...")` appends ": " and the text of the status, and evaluates to the status. It is for messages with `%m`.
//! - `log_error_synthetic!(status, "...")` evaluates to the status as well, but does not mention it.

use core::fmt;

use crate::efi::EFI_STATUS;
use crate::efi_string::{CStr16, CString16, Str8};
use crate::firmware::stall;
use crate::proto::simple_text_io::*;
use crate::runtime::{Global, system_table};
use crate::vmm::is_confidential_vm;

/// `log_full()` without a status. A level is the first argument.
#[macro_export]
macro_rules! log_full {
    ($level:expr, $($arg:tt)+) => {
        $crate::efi_log::log_internal($level, $crate::log_location!(), None, ::core::format_args!($($arg)+))
    };
}

/// `log_full()` with `%m` at the end of the text. Evaluates to the status.
#[macro_export]
macro_rules! log_full_status {
    ($level:expr, $status:expr, $($arg:tt)+) => {{
        let status: $crate::efi::EFI_STATUS = $status;
        $crate::efi_log::log_internal(
            $level, $crate::log_location!(), Some(status), ::core::format_args!($($arg)+));
        status
    }};
}

#[doc(hidden)]
#[macro_export]
macro_rules! log_location {
    () => {{
        fn f() {}
        (
            ::core::file!(),
            ::core::line!(),
            ::core::any::type_name_of_val(&f),
        )
    }};
}

macro_rules! define_log_macros {
    ($d:tt $($level:ident $plain:ident $status:ident $synthetic:ident)+) => {
        $(
            #[macro_export]
            macro_rules! $plain {
                ($d($d arg:tt)+) => { $crate::log_full!($crate::efi_log::$level, $d($d arg)+) };
            }

            #[macro_export]
            macro_rules! $status {
                ($d status:expr, $d($d arg:tt)+) => {
                    $crate::log_full_status!($crate::efi_log::$level, $d status, $d($d arg)+)
                };
            }

            #[macro_export]
            macro_rules! $synthetic {
                ($d status:expr, $d($d arg:tt)+) => {{
                    $crate::log_full!($crate::efi_log::$level, $d($d arg)+);
                    let status: $crate::efi::EFI_STATUS = $d status;
                    status
                }};
            }
        )+
    };
}

define_log_macros! { $
    LOG_ERR log_error log_error_status log_error_synthetic
    LOG_WARNING log_warning log_warning_status log_warning_synthetic
    LOG_NOTICE log_notice log_notice_status log_notice_synthetic
    LOG_INFO log_info log_info_status log_info_synthetic
    LOG_DEBUG log_debug log_debug_status log_debug_synthetic
}

pub type LogLevel = u8;
pub const LOG_EMERG: LogLevel = 0;
pub const LOG_ALERT: LogLevel = 1;
pub const LOG_CRIT: LogLevel = 2;
pub const LOG_ERR: LogLevel = 3;
pub const LOG_WARNING: LogLevel = 4;
pub const LOG_NOTICE: LogLevel = 5;
pub const LOG_INFO: LogLevel = 6;
pub const LOG_DEBUG: LogLevel = 7;

const LEVELS: [(&str, usize); 8] = [
    ("emerg", EFI_LIGHTRED),
    ("alert", EFI_LIGHTRED),
    ("crit", EFI_LIGHTRED),
    ("err", EFI_LIGHTRED),
    ("warning", EFI_YELLOW),
    ("notice", EFI_WHITE),
    ("info", EFI_WHITE),
    ("debug", EFI_LIGHTGRAY),
];

static LOG_COUNT: Global<u32> = Global::new(0);
static LOG_MAX_LEVEL: Global<LogLevel> = Global::new(LOG_INFO);

pub fn log_level_to_string(level: LogLevel) -> &'static str {
    LEVELS.get(usize::from(level)).map_or("", |l| l.0)
}

pub fn log_level_from_string(s: &[u8]) -> Option<LogLevel> {
    (LOG_EMERG..=LOG_DEBUG).find(|l| log_level_to_string(*l).as_bytes() == s)
}

pub fn log_get_max_level() -> LogLevel {
    LOG_MAX_LEVEL.get()
}

pub fn log_set_max_level(level: LogLevel) {
    LOG_MAX_LEVEL.set(level.min(LOG_DEBUG));
}

/// Whether there is such a level.
pub fn log_set_max_level_from_string(e: &[u8]) -> bool {
    log_level_from_string(e).map(log_set_max_level).is_some()
}

pub fn log_set_max_level_from_smbios() {
    if is_confidential_vm() {
        // The host is not trusted there.
        return;
    }
    let Some(level) = crate::smbios::smbios_find_oem_string(b"io.systemd.boot.loglevel=", None)
    else {
        return;
    };
    if !log_set_max_level_from_string(level) {
        log_warning!("Failed to parse log level '{}', ignoring.", Str8(level));
    }
}

/// Internal errors end here.
pub fn freeze() -> ! {
    loop {
        if system_table().is_null() {
            core::hint::spin_loop();
        } else {
            stall(60 * 1000 * 1000);
        }
    }
}

/// Without any allocation: this is what is left if nothing else works.
#[cfg_attr(
    not(target_os = "uefi"),
    expect(dead_code, reason = "only a program ends here")
)]
fn panic(message: &CStr16) -> ! {
    if !system_table().is_null() {
        let out = con_out();
        if out.mode().CursorColumn > 0 {
            out.output_string(u!("\r\n"));
        }
        out.set_attribute(EFI_TEXT_ATTR(EFI_LIGHTRED, EFI_BLACK));
        out.output_string(message);
    }
    freeze()
}

/// What a panic does.
#[cfg_attr(
    not(target_os = "uefi"),
    expect(dead_code, reason = "only a program ends here")
)]
pub(crate) fn efi_assert(info: &core::panic::PanicInfo<'_>) -> ! {
    static ASSERTING: Global<bool> = Global::new(false);
    // Out of memory, for example: then there is none for the message either.
    if ASSERTING.get() || system_table().is_null() {
        panic(u!("systemd-boot: Nested assertion failure, halting."));
    }
    ASSERTING.set(true);
    let (file, line) = info.location().map_or(("?", 0), |l| (l.file(), l.line()));
    let message = info.message();
    log_print(
        LOG_ERR,
        format_args!("systemd-boot: Assertion '{message}' failed at {file}:{line}, halting."),
    );
    freeze()
}

/// The name of a function, from that of a function inside of it.
#[doc(hidden)]
pub fn function_name(inner: &'static str) -> &'static str {
    inner
        .rsplit("::")
        .skip(1)
        .find(|s| !s.starts_with('{'))
        .unwrap_or("")
}

#[doc(hidden)]
pub fn log_internal(
    level: LogLevel,
    (file, line, function): (&str, u32, &'static str),
    status: Option<EFI_STATUS>,
    args: fmt::Arguments<'_>,
) {
    if level > log_get_max_level() {
        return;
    }
    let function = function_name(function);
    match status {
        Some(status) => log_print(
            level,
            format_args!("{file}:{line}@{function}: {args}: {status}"),
        ),
        None => log_print(level, format_args!("{file}:{line}@{function}: {args}")),
    }
}

fn log_print(level: LogLevel, args: fmt::Arguments<'_>) {
    #[cfg(not(target_os = "uefi"))]
    if system_table().is_null() {
        std::eprintln!("{args}");
        return;
    }
    let out = con_out();
    let attribute = out.mode().Attribute;
    if out.mode().CursorColumn > 0 {
        out.output_string(u!("\r\n"));
    }
    let color = LEVELS[usize::from(level.min(LOG_DEBUG))].1;
    out.set_attribute(EFI_TEXT_ATTR(color, EFI_BLACK));
    printf!("{args}");
    out.output_string(u!("\r\n"));
    out.set_attribute(attribute as usize);
    LOG_COUNT.set(LOG_COUNT.get().saturating_add(1));
}

/// Gives the user time to read what was logged since the last time, before something clears the screen.
pub fn log_wait() {
    let n = LOG_COUNT.get();
    if n > 0 {
        stall(n.min(4) as usize * 2500 * 1000);
        LOG_COUNT.set(0);
    }
}

/// Like `OutputString()`, but keeps the color: some firmware forgets it at each newline.
pub fn output_string_safe(s: &CStr16) {
    let out = con_out();
    let attribute = out.mode().Attribute as usize;
    let newline = u16::from(b'\n');
    let mut rest = s;
    while let Some(n) = crate::efi_string::strchr(rest, newline) {
        out.output_string(&CString16::from_units(&rest[..=n]));
        crate::util::set_attribute_safe(attribute);
        rest = rest.tail(n + 1);
        if rest.is_empty() {
            return;
        }
    }
    out.output_string(rest);
}
