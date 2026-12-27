//! `src/udev/udev-builtin-input_id.c`

use std::os::fd::{AsFd, AsRawFd, BorrowedFd};

use libc::c_ulong;
use nix::fcntl::OFlag;
use sd_basic::log::{LOG_DEBUG, log_enabled};
use sd_basic::string_util::yes_no;
use sd_basic::{Errno, Result};
use sd_device::{Device, log_device_debug, log_device_debug_errno};

use crate::udev_builtin::{UdevBuiltin, udev_builtin_add_property};
use crate::udev_def::EventMode;
use crate::udev_event::UdevEvent;

// From <linux/input-event-codes.h>
const INPUT_PROP_DIRECT: usize = 0x01;
const INPUT_PROP_POINTING_STICK: usize = 0x05;
const INPUT_PROP_ACCELEROMETER: usize = 0x06;
const INPUT_PROP_MAX: usize = 0x1f;
const EV_KEY: usize = 0x01;
const EV_REL: usize = 0x02;
const EV_SW: usize = 0x05;
const EV_MAX: usize = 0x1f;
const REL_X: usize = 0x00;
const REL_Y: usize = 0x01;
const REL_HWHEEL: usize = 0x06;
const REL_WHEEL: usize = 0x08;
const REL_MAX: usize = 0x0f;
const ABS_X: usize = 0x00;
const ABS_Y: usize = 0x01;
const ABS_Z: usize = 0x02;
const ABS_RX: usize = 0x03;
const ABS_PRESSURE: usize = 0x18;
const ABS_MT_SLOT: usize = 0x2f;
const ABS_MT_POSITION_X: usize = 0x35;
const ABS_MT_POSITION_Y: usize = 0x36;
const ABS_MAX: usize = 0x3f;
const BTN_MISC: usize = 0x100;
const BTN_0: usize = 0x100;
const BTN_1: usize = 0x101;
const BTN_MOUSE: usize = 0x110;
const BTN_JOYSTICK: usize = 0x120;
const BTN_DIGI: usize = 0x140;
const BTN_TOOL_PEN: usize = 0x140;
const BTN_TOOL_FINGER: usize = 0x145;
const BTN_TOUCH: usize = 0x14a;
const BTN_STYLUS: usize = 0x14b;
const KEY_OK: usize = 0x160;
const BTN_DPAD_UP: usize = 0x220;
const BTN_DPAD_RIGHT: usize = 0x223;
const KEY_ALS_TOGGLE: usize = 0x230;
const BTN_TRIGGER_HAPPY: usize = 0x2c0;
const BTN_TRIGGER_HAPPY40: usize = 0x2e7;
const KEY_MAX: usize = 0x2ff;

const BUS_I2C: u16 = 0x18;

const BITS_PER_LONG: usize = c_ulong::BITS as usize;

const fn nbits(max: usize) -> usize {
    (max - 1) / BITS_PER_LONG + 1
}

/// `struct input_absinfo`
#[repr(C)]
#[derive(Default)]
struct InputAbsinfo {
    value: i32,
    minimum: i32,
    maximum: i32,
    fuzz: i32,
    flat: i32,
    resolution: i32,
}

impl InputAbsinfo {
    fn size_mm(&self) -> i32 {
        // Resolution is defined to be in units/mm for ABS_X/Y.
        self.maximum
            .wrapping_sub(self.minimum)
            .wrapping_div(self.resolution)
    }
}

fn eviocgabs(fd: BorrowedFd, axis: usize) -> Result<InputAbsinfo> {
    let mut absinfo = InputAbsinfo::default();
    let request = nix::request_code_read!(b'E', 0x40 + axis, size_of::<InputAbsinfo>());
    // SAFETY: the kernel fills in the structure.
    Errno::result(unsafe { libc::ioctl(fd.as_raw_fd(), request, &raw mut absinfo) })?;
    Ok(absinfo)
}

fn extract_info(event: &UdevEvent) {
    let flags = OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_NONBLOCK | OFlag::O_NOCTTY;
    let Ok(fd) = event.dev.open(flags) else {
        return;
    };
    let (Ok(x), Ok(y)) = (eviocgabs(fd.as_fd(), ABS_X), eviocgabs(fd.as_fd(), ABS_Y)) else {
        return;
    };
    if x.resolution <= 0 || y.resolution <= 0 {
        return;
    }
    add_property(event, "ID_INPUT_WIDTH_MM", &x.size_mm().to_string());
    add_property(event, "ID_INPUT_HEIGHT_MM", &y.size_mm().to_string());
}

fn add_property(event: &UdevEvent, key: &str, value: &str) {
    let _ = udev_builtin_add_property(event, key, Some(value));
}

/// Capabilities, the lowest bits first.
struct Bitmask<const N: usize>([c_ulong; N]);

impl<const N: usize> Bitmask<N> {
    /// Whether every one of these is set.
    fn all(&self, bits: &[usize]) -> bool {
        bits.iter()
            .all(|bit| self.0[bit / BITS_PER_LONG] >> (bit % BITS_PER_LONG) & 1 == 1)
    }

    fn any(&self, bits: &[usize]) -> bool {
        bits.iter().any(|bit| self.all(&[*bit]))
    }

    fn count(&self, bits: impl IntoIterator<Item = usize>) -> usize {
        bits.into_iter().filter(|bit| self.all(&[*bit])).count()
    }

    /// Takes what an attribute has, hexadecimal numbers with the highest bits first.
    fn parse(dev: &Device, attr: &str, text: &str) -> Self {
        let mut bitmask = [0; N];
        for (i, word) in text.rsplit(' ').enumerate() {
            match parse_long(word) {
                Err(e) => {
                    log_device_debug_errno!(dev, e, "Ignoring {attr} block which failed to parse");
                }
                Ok(val) if i < N => bitmask[i] = val,
                Ok(val) => {
                    log_device_debug!(
                        dev,
                        "Ignoring {attr} block {val:X} which is larger than maximum size"
                    );
                }
            }
        }
        Self(bitmask)
    }
}

/// `safe_atolu_full()` with base 16
fn parse_long(s: &str) -> Result<c_ulong> {
    let val = sd_basic::parse_util::safe_atou64_full(s, 16)?;
    c_ulong::try_from(val).ok().ok_or(Errno::ERANGE)
}

fn get_cap_mask<const N: usize>(dev: &Device, attr: &str, mode: EventMode) -> Bitmask<N> {
    let text = dev.sysattr_safe_string(attr).unwrap_or_default();
    log_device_debug!(dev, "{attr} raw kernel attribute: {text}");
    let bitmask = Bitmask::<N>::parse(dev, attr, &text);

    if mode == EventMode::UdevadmTestBuiltin && log_enabled(LOG_DEBUG) {
        log_device_debug!(dev, "{attr} decoded bit map:");
        let n = bitmask.0.iter().rposition(|b| *b != 0).map_or(0, |n| n + 1);
        for (i, bits) in bitmask.0[..n].iter().enumerate() {
            let width = BITS_PER_LONG / 4;
            log_device_debug!(dev, "  bit {:4}: {bits:0width$X}\n", i * BITS_PER_LONG);
        }
    }
    bitmask
}

/// What the kernel says an input device can do.
struct Capabilities {
    bustype: u16,
    ev: Bitmask<{ nbits(EV_MAX) }>,
    abs: Bitmask<{ nbits(ABS_MAX) }>,
    rel: Bitmask<{ nbits(REL_MAX) }>,
    key: Bitmask<{ nbits(KEY_MAX) }>,
    props: Bitmask<{ nbits(INPUT_PROP_MAX) }>,
}

/// Returns the types that pointer devices are, as names of properties.
fn test_pointers(dev: &Device, caps: &Capabilities) -> Vec<&'static str> {
    let Capabilities {
        bustype,
        ev,
        abs,
        rel,
        key,
        props,
    } = caps;

    let has_keys = ev.all(&[EV_KEY]);
    let has_abs_coordinates = abs.all(&[ABS_X, ABS_Y]);
    let has_3d_coordinates = has_abs_coordinates && abs.all(&[ABS_Z]);
    if props.all(&[INPUT_PROP_ACCELEROMETER]) || (!has_keys && has_3d_coordinates) {
        return vec!["ID_INPUT_ACCELEROMETER"];
    }

    let mut is_pointing_stick = props.all(&[INPUT_PROP_POINTING_STICK]);
    let has_stylus = key.all(&[BTN_STYLUS]);
    let has_pen = key.all(&[BTN_TOOL_PEN]);
    let finger_but_no_pen = key.all(&[BTN_TOOL_FINGER]) && !has_pen;
    let has_mouse_button = key.count(BTN_MOUSE..BTN_JOYSTICK) > 0;
    let has_rel_coordinates = ev.all(&[EV_REL]) && rel.all(&[REL_X, REL_Y]);
    // Not if the device claims to have all axes.
    let has_mt_coordinates = abs.all(&[ABS_MT_POSITION_X, ABS_MT_POSITION_Y])
        && !abs.all(&[ABS_MT_SLOT, ABS_MT_SLOT - 1]);
    let is_direct = props.all(&[INPUT_PROP_DIRECT]);
    let has_touch = key.all(&[BTN_TOUCH]);
    let has_pad_buttons = key.all(&[BTN_0, BTN_1]) && !has_pen;
    let has_wheel = ev.all(&[EV_REL]) && rel.any(&[REL_WHEEL, REL_HWHEEL]);

    // Joysticks do not necessarily have buttons, e. g. rudders/pedals are joystick-like, but buttonless; they have
    // other fancy axes. Others have buttons only but no axes.
    //
    // The BTN_JOYSTICK range starts after the mouse range, so a mouse with more than 16 buttons runs into the joystick
    // range (e.g. Mad Catz Mad Catz M.M.O.TE). Skip those.
    let num_joystick_buttons = if key.all(&[BTN_JOYSTICK - 1]) {
        0
    } else {
        key.count(BTN_JOYSTICK..BTN_DIGI)
            + key.count(BTN_TRIGGER_HAPPY..=BTN_TRIGGER_HAPPY40)
            + key.count(BTN_DPAD_UP..=BTN_DPAD_RIGHT)
    };
    let num_joystick_axes = abs.count(ABS_RX..ABS_PRESSURE);
    let is_like_joystick = num_joystick_buttons > 0 || num_joystick_axes > 0;

    let (mut is_tablet, mut is_touchpad, mut is_touchscreen) = (false, false, false);
    let (mut is_abs_mouse, mut is_joystick) = (false, false);
    if has_abs_coordinates {
        if has_stylus || has_pen {
            is_tablet = true;
        } else if finger_but_no_pen && !is_direct {
            is_touchpad = true;
        } else if has_mouse_button {
            // VMware's USB mouse has absolute axes, but no touch/pressure button.
            is_abs_mouse = true;
        } else if has_touch || is_direct {
            is_touchscreen = true;
        } else {
            is_joystick = is_like_joystick;
        }
    } else {
        is_joystick = is_like_joystick;
    }

    if has_mt_coordinates {
        if has_stylus || has_pen {
            is_tablet = true;
        } else if finger_but_no_pen && !is_direct {
            is_touchpad = true;
        } else if has_touch || is_direct {
            is_touchscreen = true;
        }
    }

    let mut is_tablet_pad = is_tablet && has_pad_buttons;
    if has_pad_buttons && has_wheel && !has_rel_coordinates {
        is_tablet = true;
        is_tablet_pad = true;
    }

    // Mouse buttons, and relative axes or none at all.
    let is_mouse = !is_tablet
        && !is_touchpad
        && !is_joystick
        && has_mouse_button
        && (has_rel_coordinates || !has_abs_coordinates);

    // There is no such thing as an i2c mouse.
    if is_mouse && *bustype == BUS_I2C {
        is_pointing_stick = true;
    }

    // Some keyboards have random joystick buttons set. The well-known keys represent a (randomly picked) set of key
    // groups. A joystick may have one of those but probably not several. And a joystick with less than 2 buttons or
    // axes is not a joystick either. libinput uses similar heuristics, any changes here should be added there, too.
    if is_joystick {
        // KEY_LEFTCTRL, KEY_CAPSLOCK, KEY_NUMLOCK, KEY_INSERT, KEY_MUTE, KEY_CALC, KEY_FILE, KEY_MAIL, KEY_PLAYPAUSE,
        // KEY_BRIGHTNESSDOWN
        let well_known_keyboard_keys = [29, 58, 69, 110, 113, 140, 144, 155, 164, 224];
        let num_well_known_keys = if has_keys {
            key.count(well_known_keyboard_keys)
        } else {
            0
        };
        if num_well_known_keys >= 4 || num_joystick_buttons + num_joystick_axes < 2 {
            log_device_debug!(
                dev,
                "Input device has {num_joystick_buttons} joystick buttons and {num_joystick_axes} axes but also \
                 {num_well_known_keys} keyboard key sets, assuming this is a keyboard, not a joystick."
            );
            is_joystick = false;
        }
        if has_wheel && has_pad_buttons {
            log_device_debug!(
                dev,
                "Input device has {num_joystick_buttons} joystick buttons as well as tablet pad buttons, assuming \
                 this is a tablet pad, not a joystick."
            );
            is_joystick = false;
        }
    }

    [
        (is_pointing_stick, "ID_INPUT_POINTINGSTICK"),
        (is_mouse || is_abs_mouse, "ID_INPUT_MOUSE"),
        (is_touchpad, "ID_INPUT_TOUCHPAD"),
        (is_touchscreen, "ID_INPUT_TOUCHSCREEN"),
        (is_joystick, "ID_INPUT_JOYSTICK"),
        (is_tablet, "ID_INPUT_TABLET"),
        (is_tablet_pad, "ID_INPUT_TABLET_PAD"),
    ]
    .into_iter()
    .filter_map(|(is, name)| is.then_some(name))
    .collect()
}

/// The same for devices with keys.
fn test_key(dev: &Device, caps: &Capabilities) -> Vec<&'static str> {
    if !caps.ev.all(&[EV_KEY]) {
        log_device_debug!(dev, "test_key: no EV_KEY capability");
        return Vec::new();
    }

    // Only consider KEY_* here, not BTN_*.
    let mut found = false;
    for (i, bits) in caps.key.0[..BTN_MISC / BITS_PER_LONG].iter().enumerate() {
        found = *bits != 0;
        log_device_debug!(
            dev,
            "test_key: checking bit block {} for any keys; found={}",
            i * BITS_PER_LONG,
            yes_no(found)
        );
        if found {
            break;
        }
    }
    // If there are no keys in the lower block, check the ranges of keys above BTN_MISC.
    if !found
        && let Some(key) = (KEY_OK..BTN_DPAD_UP)
            .chain(KEY_ALS_TOGGLE..BTN_TRIGGER_HAPPY)
            .find(|bit| caps.key.all(&[*bit]))
    {
        log_device_debug!(dev, "test_key: Found key {key:x} in high block");
        found = true;
    }

    let mut types = Vec::new();
    if found {
        types.push("ID_INPUT_KEY");
    }
    // The first 32 bits are ESC, numbers, and Q to D. All of those are a full keyboard. Bit 0 is KEY_RESERVED.
    if caps.key.0[0] & 0xFFFFFFFE == 0xFFFFFFFE {
        types.push("ID_INPUT_KEYBOARD");
    }
    types
}

/// The real input device. The one of the event is very likely a child of it, like eventN.
fn find_input_device(dev: &Device) -> Option<Device> {
    let mut pdev = dev.clone();
    while pdev.sysattr_value("capabilities/ev").is_err() {
        pdev = pdev.parent_with_subsystem_devtype("input", None).ok()?;
    }
    Some(pdev)
}

fn builtin_input_id(event: &mut UdevEvent, _argv: &[String]) -> Result {
    let dev = &event.dev;
    if let Some(pdev) = find_input_device(dev) {
        let mode = event.event_mode;
        let bustype = pdev.sysattr_u16("id/bustype", 16).unwrap_or(0);

        // Also tells that this does not have to be called again for the device.
        add_property(event, "ID_INPUT", "1");
        let caps = Capabilities {
            bustype,
            ev: get_cap_mask(&pdev, "capabilities/ev", mode),
            abs: get_cap_mask(&pdev, "capabilities/abs", mode),
            rel: get_cap_mask(&pdev, "capabilities/rel", mode),
            key: get_cap_mask(&pdev, "capabilities/key", mode),
            props: get_cap_mask(&pdev, "properties", mode),
        };

        let mut types = test_pointers(dev, &caps);
        types.extend(test_key(dev, &caps));
        // Some evdev nodes have only a scrollwheel.
        if types.is_empty() && caps.ev.all(&[EV_REL]) && caps.rel.any(&[REL_WHEEL, REL_HWHEEL]) {
            types.push("ID_INPUT_KEY");
        }
        if caps.ev.all(&[EV_SW]) {
            types.push("ID_INPUT_SWITCH");
        }
        for name in types {
            add_property(event, name, "1");
        }
    }

    if dev.sysname_startswith(&["event"])?.is_some() {
        extract_info(event);
    }
    Ok(())
}

pub const UDEV_BUILTIN_INPUT_ID: UdevBuiltin = UdevBuiltin {
    name: "input_id",
    cmd: builtin_input_id,
    help: "Input device properties",
    init: None,
    exit: None,
    should_reload: None,
    run_once: false,
};
