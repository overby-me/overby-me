//! `src/boot/console.c`: keys and modes of the console, and the option `console=` for the kernel.

use alloc::vec::Vec;
use core::ptr;

use crate::device_path_util::{DevicePath, device_path_to_str};
use crate::efi::*;
use crate::efi_log::log_wait;
use crate::efi_string::{CStr16, CString16, efi_fnmatch};
use crate::firmware::{handle_device_path, handle_protocol, locate_handles, locate_protocol};
use crate::proto::device_path::*;
use crate::proto::graphics_output::EFI_GRAPHICS_OUTPUT_PROTOCOL;
use crate::proto::pci_io::*;
use crate::proto::simple_text_io::*;
use crate::runtime::{BS, Global, ST};

const SYSTEM_FONT_WIDTH: u64 = 8;
const SYSTEM_FONT_HEIGHT: u64 = 19;
const HORIZONTAL_MAX_OK: u32 = 1920;
const VERTICAL_MAX_OK: u32 = 1080;
const VIEWPORT_RATIO: u64 = 10;

// Left and right are the same key here.
pub const EFI_SHIFT_PRESSED: u32 = EFI_RIGHT_SHIFT_PRESSED | EFI_LEFT_SHIFT_PRESSED;
pub const EFI_CONTROL_PRESSED: u32 = EFI_RIGHT_CONTROL_PRESSED | EFI_LEFT_CONTROL_PRESSED;
pub const EFI_ALT_PRESSED: u32 = EFI_RIGHT_ALT_PRESSED | EFI_LEFT_ALT_PRESSED;
pub const EFI_LOGO_PRESSED: u32 = EFI_RIGHT_LOGO_PRESSED | EFI_LEFT_LOGO_PRESSED;

/// `KEYPRESS()`: a key as modifiers, scan code and character, to be matched.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Key {
    pub modifiers: u32,
    pub scan: u16,
    pub unicode: u16,
}

impl Key {
    /// Half a surrogate pair is no `char`, and no key that anything is waiting for.
    pub fn parts(self) -> (u32, u16, char) {
        let c = char::from_u32(self.unicode.into()).unwrap_or(char::REPLACEMENT_CHARACTER);
        (self.modifiers, self.scan, c)
    }
}

/// UEFI requires 80x25, which has this number.
pub const CONSOLE_MODE_80_25: i64 = 0;
/// 80x50, may be there.
pub const CONSOLE_MODE_80_50: i64 = 1;
/// The first one that the manufacturer has added.
pub const CONSOLE_MODE_FIRMWARE_FIRST: i64 = 2;
pub const CONSOLE_MODE_RANGE_MIN: i64 = 0;
pub const CONSOLE_MODE_RANGE_MAX: i64 = i32::MAX as i64;

// These are ours, and stand for a mode of the firmware.
pub const CONSOLE_MODE_KEEP: i64 = CONSOLE_MODE_RANGE_MAX + 1;
pub const CONSOLE_MODE_NEXT: i64 = CONSOLE_MODE_RANGE_MAX + 2;
pub const CONSOLE_MODE_AUTO: i64 = CONSOLE_MODE_RANGE_MAX + 3;
pub const CONSOLE_MODE_FIRMWARE_MAX: i64 = CONSOLE_MODE_RANGE_MAX + 4;

/// An event of the firmware that belongs to us.
struct Timer(EFI_EVENT);

impl Drop for Timer {
    fn drop(&mut self) {
        // SAFETY: from CreateEvent().
        unsafe { (BS().CloseEvent)(self.0) };
    }
}

fn check_event(event: EFI_EVENT) -> EFI_STATUS {
    // SAFETY: the firmware checks the event.
    unsafe { (BS().CheckEvent)(event) }
}

/// Where keys come from: the console, and the first device that the firmware has.
type Inputs = (Option<TextInputEx>, Option<TextInputEx>);

fn find_inputs() -> Inputs {
    // Some firmware only pretends to have this protocol, and its event does not work.
    let works = |i: &TextInputEx| check_event(i.WaitForKeyEx) != EFI_INVALID_PARAMETER;
    let extra = locate_protocol().ok().filter(works);
    let con = handle_protocol(ST().ConsoleInHandle).ok().filter(works);
    (con, extra.filter(|e| con != Some(*e)))
}

/// Waits for a key, but not longer than `timeout_usec` unless that is `u64::MAX`.
///
/// This is not as easy as it sounds. `TextInputEx` tells about modifiers, but is not always there, and sometimes does not work. On some
/// firmware reading from the default device blocks for good, although it says that there is a key. The devices can also be two views of the
/// same one and then have every key twice. So we take `TextInputEx` of the console if there is one, and look at the first device that has it,
/// too: if a key comes from there, that is the one from then on. A timer limits the time, so that no function has to be called that could
/// block.
pub fn console_key_read(timeout_usec: u64) -> Result<Key> {
    static INPUTS: Global<Option<Inputs>> = Global::new(None);
    let (mut con_in_ex, extra_in_ex) = INPUTS.get().unwrap_or_else(find_inputs);
    INPUTS.set(Some((con_in_ex, extra_in_ex)));

    let mut timer = ptr::null_mut();
    // SAFETY: there is a place for the result.
    unsafe { (BS().CreateEvent)(EVT_TIMER, 0, ptr::null(), ptr::null(), &raw mut timer) }
        .ok()
        .map_err(|err| log_error_status!(err, "Error creating timer event"))?;
    let timer = Timer(timer);

    let events = [
        timer.0,
        con_in_ex.map_or_else(|| con_in().WaitForKey, |i| i.WaitForKeyEx),
        extra_in_ex.map_or(ptr::null_mut(), |i| i.WaitForKeyEx),
    ];
    wait_for_key(
        &events[..if extra_in_ex.is_some() { 3 } else { 2 }],
        timeout_usec,
    )?;

    if let Some(extra) = extra_in_ex
        && check_event(extra.WaitForKeyEx) == EFI_SUCCESS
    {
        con_in_ex = Some(extra);
        INPUTS.set(Some((con_in_ex, None)));
    }

    // Not from the other protocol if there is this one: they could have different keys.
    if let Some(input) = con_in_ex {
        let data = input.read_key_stroke_ex()?;
        let state = data.KeyState.KeyShiftState;
        let mut modifiers = 0;
        if state & EFI_SHIFT_STATE_VALID != 0 {
            for key in [EFI_CONTROL_PRESSED, EFI_ALT_PRESSED, EFI_LOGO_PRESSED] {
                if state & key != 0 {
                    modifiers |= key;
                }
            }
            // Shift and f is "F" and nothing else, but not every firmware knows.
            if state & EFI_SHIFT_PRESSED != 0 && data.Key.UnicodeChar == 0 {
                modifiers |= EFI_SHIFT_PRESSED;
            }
        }
        return Ok(Key {
            modifiers,
            scan: data.Key.ScanCode,
            unicode: data.Key.UnicodeChar,
        });
    }
    if check_event(con_in().WaitForKey) == EFI_SUCCESS {
        let key = con_in().read_key_stroke()?;
        return Ok(Key {
            modifiers: 0,
            scan: key.ScanCode,
            unicode: key.UnicodeChar,
        });
    }
    Err(EFI_NOT_READY)
}

/// Waits until one of the events happens. The first is the timer, and an `EFI_TIMEOUT`.
fn wait_for_key(events: &[EFI_EVENT], mut timeout_usec: u64) -> Result {
    const WATCHDOG_TIMEOUT_SEC: usize = 5 * 60;
    const WATCHDOG_PING_USEC: u64 = WATCHDOG_TIMEOUT_SEC as u64 / 2 * 1000 * 1000;
    let ping_watchdog = || {
        // SAFETY: without data there is nothing to go wrong.
        unsafe { (BS().SetWatchdogTimer)(WATCHDOG_TIMEOUT_SEC, 0x10000, 0, ptr::null()) };
    };
    // The watchdog is for users that never press a key, and for firmware that does not return from WaitForEvent().
    loop {
        // In units of 100 ns
        let time = timeout_usec.min(WATCHDOG_PING_USEC) * 10;
        // SAFETY: the timer is ours.
        unsafe { (BS().SetTimer)(events[0], TimerRelative, time) }
            .ok()
            .map_err(|err| log_error_status!(err, "Error arming timer event"))?;

        ping_watchdog();
        let mut index = 0;
        // SAFETY: there are as many events, and a place for the result.
        let status = unsafe { (BS().WaitForEvent)(events.len(), events.as_ptr(), &raw mut index) };
        ping_watchdog();
        status
            .ok()
            .map_err(|err| log_error_status!(err, "Error waiting for events"))?;

        if index != 0 {
            return Ok(());
        }
        if timeout_usec == u64::MAX {
            continue;
        }
        if timeout_usec <= WATCHDOG_PING_USEC {
            return Err(EFI_TIMEOUT);
        }
        timeout_usec -= WATCHDOG_PING_USEC;
    }
}

fn change_mode(mode: i64) -> Result {
    let number = |mode: i64| {
        usize::try_from(mode.clamp(CONSOLE_MODE_RANGE_MIN, CONSOLE_MODE_RANGE_MAX)).unwrap_or(0)
    };
    let out = con_out();
    let old_mode = i64::from(out.mode().Mode);

    log_wait();
    let status = out.set_mode(number(mode));
    if status != EFI_SUCCESS && out.set_mode(number(old_mode)) != EFI_SUCCESS {
        // Maybe the device is on fire?
        out.reset(true);
        out.set_mode(number(CONSOLE_MODE_RANGE_MIN));
    }
    status.ok()
}

/// Width and height in pixels
pub fn query_screen_resolution() -> Result<(u32, u32)> {
    let go = locate_protocol::<EFI_GRAPHICS_OUTPUT_PROTOCOL>()?;
    if go.Mode.is_null() {
        return Err(EFI_DEVICE_ERROR);
    }
    // SAFETY: the firmware keeps it current.
    let mode = unsafe { go.Mode.read() };
    if mode.Info.is_null() {
        return Err(EFI_DEVICE_ERROR);
    }
    // SAFETY: as above.
    let info = unsafe { mode.Info.read() };
    Ok((info.HorizontalResolution, info.VerticalResolution))
}

fn get_auto_mode() -> i64 {
    let mode = con_out().mode();
    if let Ok((width, height)) = query_screen_resolution() {
        // Up to full HD the mode is most likely good. On a larger screen it is if the text covers at least a tenth of it.
        let keep = if width <= HORIZONTAL_MAX_OK && height <= VERTICAL_MAX_OK {
            true
        } else {
            let (x_max, y_max) = console_query_mode();
            let screen_area = u64::from(width) * u64::from(height);
            let text_area = (SYSTEM_FONT_WIDTH * SYSTEM_FONT_HEIGHT)
                .saturating_mul(x_max as u64)
                .saturating_mul(y_max as u64);
            text_area != 0 && screen_area / text_area < VIEWPORT_RATIO
        };
        if keep {
            return mode.Mode.into();
        }
    }

    // The text would be tiny. The first mode of the manufacturer should be a good one, otherwise try another than 0, which the user has
    // probably had trouble with.
    let max = i64::from(mode.MaxMode);
    if max > CONSOLE_MODE_FIRMWARE_FIRST {
        CONSOLE_MODE_FIRMWARE_FIRST
    } else if max > CONSOLE_MODE_80_50 {
        CONSOLE_MODE_80_50
    } else {
        CONSOLE_MODE_80_25
    }
}

/// The one after `mode`, or before it if `direction` is -1. It begins again at the end, and when `mode` is out of range.
fn next_mode(mode: i64, direction: i64) -> i64 {
    let last = i64::from(con_out().mode().MaxMode) - 1;
    if direction > 0 {
        if mode < CONSOLE_MODE_RANGE_MIN || mode >= last {
            return CONSOLE_MODE_RANGE_MIN;
        }
    } else if mode <= CONSOLE_MODE_RANGE_MIN || mode > last {
        return last;
    }
    mode + direction
}

/// Changes the mode. If one does not work, the others are tried.
pub fn console_set_mode(mode: i64) -> Result {
    let current = con_out().mode();
    let (current, max) = (i64::from(current.Mode), i64::from(current.MaxMode));
    if max <= 0 {
        return if mode == CONSOLE_MODE_KEEP {
            Ok(())
        } else {
            Err(EFI_UNSUPPORTED)
        };
    }

    let mut direction = 1;
    let mut target = match mode {
        // Unless it is invalid
        CONSOLE_MODE_KEEP if (CONSOLE_MODE_RANGE_MIN..max).contains(&current) => return Ok(()),
        CONSOLE_MODE_KEEP => CONSOLE_MODE_RANGE_MIN,
        CONSOLE_MODE_NEXT => next_mode(current, direction),
        CONSOLE_MODE_AUTO => get_auto_mode(),
        CONSOLE_MODE_FIRMWARE_MAX => {
            direction = -1;
            max - 1
        }
        mode => mode,
    };
    let mut attempt = 0;
    loop {
        let r = change_mode(target);
        if r.is_ok() || attempt >= i64::from(con_out().mode().MaxMode) - 1 {
            return r;
        }
        target = next_mode(target, direction);
        attempt += 1;
    }
}

/// Columns and rows. If the firmware does not say, those that the specification requires.
pub fn console_query_mode() -> (usize, usize) {
    let mode = con_out().mode().Mode;
    con_out()
        .query_mode(mode as usize)
        .unwrap_or(if i64::from(mode) == CONSOLE_MODE_80_50 {
            (80, 50)
        } else {
            (80, 25)
        })
}

fn has_virtio_console_pci_device() -> bool {
    let handles = match locate_handles::<EFI_PCI_IO_PROTOCOL>() {
        Ok(handles) => handles,
        Err(err) => {
            log_debug_status!(
                err,
                "Failed to locate PCI I/O protocol handles, assuming no VirtIO console"
            );
            return false;
        }
    };
    if handles.is_empty() {
        log_debug!("No PCI devices found, not scanning for VirtIO console.");
        return false;
    }
    log_debug!(
        "Found {} PCI devices, scanning for VirtIO console...",
        handles.len()
    );

    let mut n_virtio_console = 0;
    for (i, handle) in handles.into_iter().enumerate() {
        let Ok(pci_io) = handle_protocol::<EFI_PCI_IO_PROTOCOL>(handle) else {
            continue;
        };
        // The vendor and the device come first in the configuration space.
        let mut id = [0u16; 2];
        // SAFETY: there is room for two units of 16 bits.
        let status = unsafe {
            (pci_io.PciRead)(
                pci_io.as_ptr(),
                EfiPciIoWidthUint16,
                0,
                id.len(),
                id.as_mut_ptr().cast(),
            )
        };
        if status != EFI_SUCCESS {
            continue;
        }
        log_debug!("PCI device {i}: vendor={:04x} device={:04x}", id[0], id[1]);
        if id == [PCI_VENDOR_ID_REDHAT, PCI_DEVICE_ID_VIRTIO_CONSOLE] {
            n_virtio_console += 1;
        }
        if n_virtio_console > 1 {
            log_debug!(
                "There is more than one VirtIO console PCI device, cannot determine which one is the console."
            );
            return false;
        }
    }
    if n_virtio_console == 0 {
        log_debug!("No VirtIO console PCI device found.");
        return false;
    }
    log_debug!("Found exactly one VirtIO console PCI device.");
    true
}

fn has_graphics_output() -> bool {
    match locate_protocol::<EFI_GRAPHICS_OUTPUT_PROTOCOL>() {
        Ok(_) => {
            log_debug!("EFI Graphics Output Protocol found.");
            true
        }
        Err(err) => {
            log_debug_status!(err, "No EFI Graphics Output Protocol found");
            false
        }
    }
}

/// The number of the serial port in the path: the UID of a PNP0501 is 0 for COM1, 1 for COM2 and so on.
fn device_path_get_uart_index(dp: &DevicePath) -> Option<u32> {
    dp.nodes()
        .filter(|n| n.is(ACPI_DEVICE_PATH, ACPI_DP))
        .find_map(|n| {
            let hid = u32::from_le_bytes(n.field(0)?);
            let uid = u32::from_le_bytes(n.field(4)?);
            (hid == EISA_PNP_ID(0x0501)).then_some(uid)
        })
}

/// The serial port that the console is on, if it is on exactly one.
fn find_serial_console_index() -> Option<u32> {
    let text = |dp: &DevicePath| device_path_to_str(dp).unwrap_or_default();

    if let Ok(dp) = handle_device_path(ST().ConsoleOutHandle) {
        log_debug!("ConOut device path: {}", text(&dp));
        let index = device_path_get_uart_index(&dp);
        match index {
            Some(index) => log_debug!("ConOut is a serial console (port index {index})."),
            None => log_debug!("ConOut device path does not contain a PNP0501 UART node."),
        }
        return index;
    }

    // Several devices share the output, and it is none itself.
    log_debug!("ConOut handle has no device path, enumerating text output handles...");
    let Ok(handles) = locate_handles::<EFI_SIMPLE_TEXT_OUTPUT_PROTOCOL>() else {
        log_debug!("Failed to enumerate text output handles.");
        return None;
    };
    let mut found = None;
    for (i, handle) in handles.into_iter().enumerate() {
        let Ok(dp) = handle_device_path(handle) else {
            continue;
        };
        log_debug!("Text output handle {i} device path: {}", text(&dp));
        let Some(index) = device_path_get_uart_index(&dp) else {
            continue;
        };
        log_debug!("Text output handle {i} is a serial console (port index {index}).");
        if found.is_some_and(|f| f != index) {
            log_debug!(
                "Multiple serial consoles with different port indices found, cannot determine which one to use."
            );
            return None;
        }
        found = Some(index);
    }
    if found.is_none() {
        log_debug!("No serial console found among text output handles.");
    }
    found
}

/// By address, not as ttyS*: that works from the beginning, and the kernel changes to the right ttyS* later.
fn serial_console_arg(index: u32) -> Option<&'static CStr16> {
    match index {
        0 => Some(u!("console=uart,io,0x3f8")),
        1 => Some(u!("console=uart,io,0x2f8")),
        2 => Some(u!("console=uart,io,0x3e8")),
        3 => Some(u!("console=uart,io,0x2e8")),
        _ => None,
    }
}

/// Without a console= in the command line, adds those that there are.
///
/// The kernel uses all of them, and the last one is /dev/console. So they come in this order: a serial port if there is exactly one (only on
/// x86, elsewhere the numbers are not known and the kernel looks itself), a VirtIO console if there is exactly one, and the screen, so that
/// it stays the main console. If there is nothing but a screen, nothing is added, since that is the default. A device of VirtIO need not be a
/// console, qemu-guest-agent has one too, but the kernel ignores an option for one that never comes.
///
/// This is not measured, it follows from the hardware.
pub fn cmdline_append_console(cmdline: &mut Option<CString16>) {
    if let Some(cmdline) = cmdline
        && (efi_fnmatch(u!("console=*"), cmdline) || efi_fnmatch(u!("* console=*"), cmdline))
    {
        log_debug!("Kernel command line already contains console=, not adding one.");
        return;
    }

    let mut args = Vec::new();
    if cfg!(any(target_arch = "x86", target_arch = "x86_64")) {
        args.extend(find_serial_console_index().and_then(serial_console_arg));
    }
    if has_virtio_console_pci_device() {
        args.push(u!("console=hvc0"));
    }
    if args.is_empty() {
        log_debug!(
            "No serial or VirtIO console found, not adding console= to kernel command line."
        );
        return;
    }
    if has_graphics_output() {
        args.push(u!("console=tty0"));
    }
    for arg in args {
        log_debug!("Appending {arg} to kernel command line.");
        *cmdline = Some(match cmdline.take() {
            Some(old) if !old.is_empty() => concat16!(old, " ", arg),
            _ => arg.to_cstring16(),
        });
    }
}
