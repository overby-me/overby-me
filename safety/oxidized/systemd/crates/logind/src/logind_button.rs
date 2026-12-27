//! `src/login/logind-button.c`: power keys, the lid and the like.

use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::rc::Rc;

use nix::fcntl::{OFlag, open};
use nix::sys::stat::Mode;
use sd_basic::async_util::asynchronous_close;
use sd_basic::log::{LOG_DEBUG, LOG_INFO, LOG_WARNING};
use sd_basic::sd_messages::*;
use sd_basic::time::{USEC_PER_SEC, Usec};
use sd_basic::{
    Errno, Result, log_debug, log_error_errno, log_full_errno, log_info, log_struct,
    log_warning_errno,
};
use sd_event::{PRIORITY_IDLE, SourceId};

use crate::logind::{ButtonId, LongPress, Manager};
use crate::logind_action::{HandleAction, manager_handle_action};
use crate::logind_core::{manager_is_docked_or_external_displays, manager_is_on_external_power};
use crate::logind_dbus::manager_send_changed;
use crate::logind_inhibit::InhibitWhat;

const LONG_PRESS_DURATION: Usec = 5 * USEC_PER_SEC;

const EV_SYN: u16 = 0x00;
const EV_KEY: u16 = 0x01;
const EV_SW: u16 = 0x05;

const KEY_ESC: u16 = 1;
const KEY_LEFTCTRL: u16 = 29;
const KEY_LEFTSHIFT: u16 = 42;
const KEY_RIGHTSHIFT: u16 = 54;
const KEY_LEFTALT: u16 = 56;
const KEY_RIGHTCTRL: u16 = 97;
const KEY_RIGHTALT: u16 = 100;
const KEY_POWER: u16 = 116;
/// Suspend to RAM.
const KEY_SLEEP: u16 = 142;
/// Suspend to disk, what everybody else calls hibernation.
const KEY_SUSPEND: u16 = 205;
const KEY_POWER2: u16 = 0x164;
/// Meant for media players, but it is what the key for a reboot sends.
const KEY_RESTART: u16 = 0x198;
const KEY_MAX: usize = 0x2ff;

const SW_LID: u16 = 0x00;
const SW_DOCK: u16 = 0x05;

const KEYS_INTERESTED: [u16; 12] = [
    KEY_ESC,
    KEY_LEFTCTRL,
    KEY_LEFTSHIFT,
    KEY_RIGHTSHIFT,
    KEY_LEFTALT,
    KEY_RIGHTCTRL,
    KEY_RIGHTALT,
    KEY_POWER,
    KEY_SLEEP,
    KEY_SUSPEND,
    KEY_POWER2,
    KEY_RESTART,
];

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct ButtonModifierMask: u32 {
        const LEFT_SHIFT = 1 << 0;
        const RIGHT_SHIFT = 1 << 1;
        const LEFT_CTRL = 1 << 2;
        const RIGHT_CTRL = 1 << 3;
        const LEFT_ALT = 1 << 4;
        const RIGHT_ALT = 1 << 5;

        const SHIFT = Self::LEFT_SHIFT.bits() | Self::RIGHT_SHIFT.bits();
        const CTRL = Self::LEFT_CTRL.bits() | Self::RIGHT_CTRL.bits();
        const ALT = Self::LEFT_ALT.bits() | Self::RIGHT_ALT.bits();
    }
}

const KEYCODE_MODIFIERS: [(u16, ButtonModifierMask); 6] = [
    (KEY_LEFTSHIFT, ButtonModifierMask::LEFT_SHIFT),
    (KEY_RIGHTSHIFT, ButtonModifierMask::RIGHT_SHIFT),
    (KEY_LEFTCTRL, ButtonModifierMask::LEFT_CTRL),
    (KEY_RIGHTCTRL, ButtonModifierMask::RIGHT_CTRL),
    (KEY_LEFTALT, ButtonModifierMask::LEFT_ALT),
    (KEY_RIGHTALT, ButtonModifierMask::RIGHT_ALT),
];

impl ButtonModifierMask {
    fn from_keycode(code: u16) -> Self {
        KEYCODE_MODIFIERS
            .iter()
            .find(|(k, _)| *k == code)
            .map_or(Self::empty(), |(_, mask)| *mask)
    }

    fn is_secure_attention(self) -> bool {
        [Self::SHIFT, Self::CTRL, Self::ALT]
            .into_iter()
            .all(|modifier| self.intersects(modifier))
    }
}

/// Long enough for all keys and types, in the units the kernel uses.
type BitSet = [libc::c_ulong; KEY_MAX / libc::c_ulong::BITS as usize + 1];
const EMPTY: BitSet = [0; KEY_MAX / libc::c_ulong::BITS as usize + 1];

fn bitset_get(bits: &BitSet, i: u16) -> bool {
    bits[i as usize / libc::c_ulong::BITS as usize] >> (i as u32 % libc::c_ulong::BITS) & 1 != 0
}

fn bitset(l: &[u16]) -> BitSet {
    let mut bits = EMPTY;
    for i in l {
        bits[*i as usize / libc::c_ulong::BITS as usize] |= 1 << (*i as u32 % libc::c_ulong::BITS);
    }
    bits
}

pub struct Button {
    pub name: String,
    pub seat: Option<String>,
    pub fd: Option<OwnedFd>,

    pub io_event_source: Option<SourceId>,
    pub check_event_source: Option<SourceId>,

    pub button_modifier_mask: ButtonModifierMask,

    pub lid_closed: bool,
    pub docked: bool,
}

pub fn button_new(m: &mut Manager, name: &str) -> Result<ButtonId> {
    m.buttons.insert(Button {
        name: name.into(),
        seat: None,
        fd: None,
        io_event_source: None,
        check_event_source: None,
        button_modifier_mask: ButtonModifierMask::empty(),
        lid_closed: false,
        docked: false,
    })
}

pub fn button_free(m: &mut Manager, b: ButtonId) {
    for key in LongPressKey::ALL {
        if key.source(m).is_some_and(|(owner, _)| owner == b) {
            stop_long_press(m, key);
        }
    }
    let Some(button) = m.buttons.remove(b) else {
        return;
    };
    for mut source in [button.io_event_source, button.check_event_source] {
        m.daemon.event.drop_source(&mut source);
    }
    // This can take long, for some devices.
    if let Some(fd) = button.fd {
        asynchronous_close(fd);
    }
}

pub fn button_set_seat(m: &mut Manager, b: ButtonId, sn: &str) {
    m[b].seat = Some(sn.into());
}

fn button_lid_switch_handle_action(m: &mut Manager, is_edge: bool, seat: Option<&str>) {
    let handle_action = if manager_is_docked_or_external_displays(m) {
        m.handle_lid_switch_docked
    } else if let Some(action) = m.handle_lid_switch_ep
        && manager_is_on_external_power()
    {
        action
    } else {
        m.handle_lid_switch
    };
    let ignore_inhibited = m.lid_switch_ignore_inhibited;
    let _ = manager_handle_action(
        m,
        InhibitWhat::HANDLE_LID_SWITCH,
        handle_action,
        ignore_inhibited,
        is_edge,
        seat,
    );
}

/// Has us look again after every event, as long as the lid is closed: what kept us from suspending may be over.
fn button_install_check_event_source(m: &mut Manager, b: ButtonId) -> Result {
    if m[b].check_event_source.is_some() {
        return Ok(());
    }
    let handler = Rc::new(move |m: &mut Manager, _, _| {
        let seat = m[b].seat.clone();
        button_lid_switch_handle_action(m, false, seat.as_deref());
        Ok(())
    });
    let source = m.daemon.event.add_post(handler)?;
    m[b].check_event_source = Some(source);
    m.daemon.event.set_priority(source, PRIORITY_IDLE + 1)
}

/// The keys that do something else when they are held down.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LongPressKey {
    Power,
    Reboot,
    Suspend,
    Hibernate,
}

impl LongPressKey {
    const ALL: [Self; 4] = [Self::Power, Self::Reboot, Self::Suspend, Self::Hibernate];

    fn from_keycode(code: u16) -> Option<Self> {
        Some(match code {
            KEY_POWER | KEY_POWER2 => Self::Power,
            KEY_RESTART => Self::Reboot,
            KEY_SLEEP => Self::Suspend,
            KEY_SUSPEND => Self::Hibernate,
            _ => return None,
        })
    }

    fn name(self) -> &'static str {
        match self {
            Self::Power => "Power",
            Self::Reboot => "Reboot",
            Self::Suspend => "Suspend",
            Self::Hibernate => "Hibernate",
        }
    }

    fn message_ids(self) -> (&'static str, &'static str) {
        match self {
            Self::Power => (SD_MESSAGE_POWER_KEY, SD_MESSAGE_POWER_KEY_LONG_PRESS),
            Self::Reboot => (SD_MESSAGE_REBOOT_KEY, SD_MESSAGE_REBOOT_KEY_LONG_PRESS),
            Self::Suspend => (SD_MESSAGE_SUSPEND_KEY, SD_MESSAGE_SUSPEND_KEY_LONG_PRESS),
            Self::Hibernate => (
                SD_MESSAGE_HIBERNATE_KEY,
                SD_MESSAGE_HIBERNATE_KEY_LONG_PRESS,
            ),
        }
    }

    fn inhibit_what(self) -> InhibitWhat {
        match self {
            Self::Power => InhibitWhat::HANDLE_POWER_KEY,
            Self::Reboot => InhibitWhat::HANDLE_REBOOT_KEY,
            Self::Suspend => InhibitWhat::HANDLE_SUSPEND_KEY,
            Self::Hibernate => InhibitWhat::HANDLE_HIBERNATE_KEY,
        }
    }

    /// What to do for a short and a long press.
    fn actions(self, m: &Manager) -> (HandleAction, HandleAction) {
        match self {
            Self::Power => (m.handle_power_key, m.handle_power_key_long_press),
            Self::Reboot => (m.handle_reboot_key, m.handle_reboot_key_long_press),
            Self::Suspend => (m.handle_suspend_key, m.handle_suspend_key_long_press),
            Self::Hibernate => (m.handle_hibernate_key, m.handle_hibernate_key_long_press),
        }
    }

    fn ignore_inhibited(self, m: &Manager) -> bool {
        match self {
            Self::Power => m.power_key_ignore_inhibited,
            Self::Reboot => m.reboot_key_ignore_inhibited,
            Self::Suspend => m.suspend_key_ignore_inhibited,
            Self::Hibernate => m.hibernate_key_ignore_inhibited,
        }
    }

    fn source(self, m: &mut Manager) -> &mut LongPress {
        match self {
            Self::Power => &mut m.power_key_long_press_event_source,
            Self::Reboot => &mut m.reboot_key_long_press_event_source,
            Self::Suspend => &mut m.suspend_key_long_press_event_source,
            Self::Hibernate => &mut m.hibernate_key_long_press_event_source,
        }
    }
}

fn stop_long_press(m: &mut Manager, key: LongPressKey) {
    if let Some((_, source)) = key.source(m).take() {
        m.daemon.event.remove(source);
    }
}

fn start_long_press(m: &mut Manager, b: ButtonId, key: LongPressKey) {
    if key.source(m).is_some() {
        return;
    }
    let handler = Rc::new(move |m: &mut Manager, _, _| {
        stop_long_press(m, key);
        button_pressed(m, b, key, true);
        Ok(())
    });
    match m
        .daemon
        .event
        .add_time_relative(libc::CLOCK_MONOTONIC, LONG_PRESS_DURATION, 0, handler)
    {
        Ok(source) => *key.source(m) = Some((b, source)),
        Err(e) => drop(log_warning_errno!(
            e,
            "Failed to add long press timer event, ignoring"
        )),
    }
}

fn button_pressed(m: &mut Manager, b: ButtonId, key: LongPressKey, long: bool) {
    let ((short_id, long_id), (short_action, long_action)) = (key.message_ids(), key.actions(m));
    let (duration, id, action) = if long {
        ("long", long_id, long_action)
    } else {
        ("short", short_id, short_action)
    };
    log_struct!(LOG_INFO, ["MESSAGE_ID" => id], "{} key pressed {duration}.", key.name());

    let (seat, ignore_inhibited) = (m[b].seat.clone(), key.ignore_inhibited(m));
    let _ = manager_handle_action(
        m,
        key.inhibit_what(),
        action,
        ignore_inhibited,
        true,
        seat.as_deref(),
    );
}

fn button_dispatch(m: &mut Manager, b: ButtonId) -> Result {
    const SIZE: usize = size_of::<libc::input_event>();
    let Some(fd) = &m[b].fd else { return Ok(()) };
    let mut buffer = [0; SIZE];
    match nix::unistd::read(fd, &mut buffer) {
        Ok(SIZE) => (),
        Ok(_) => return Err(Errno::EIO),
        Err(Errno::EAGAIN) => return Ok(()),
        Err(e) => return Err(e),
    }
    let at = SIZE - 8;
    let type_ = u16::from_ne_bytes([buffer[at], buffer[at + 1]]);
    let code = u16::from_ne_bytes([buffer[at + 2], buffer[at + 3]]);
    let value = i32::from_ne_bytes([
        buffer[at + 4],
        buffer[at + 5],
        buffer[at + 6],
        buffer[at + 7],
    ]);

    match (type_, value) {
        (EV_KEY, 1..) => button_key_down(m, b, code),
        (EV_KEY, 0) => button_key_up(m, b, code),
        (EV_SW, 1..) => button_switch(m, b, code, true),
        (EV_SW, 0) => button_switch(m, b, code, false),
        _ => (),
    }
    Ok(())
}

fn button_key_down(m: &mut Manager, b: ButtonId, code: u16) {
    if let Some(key) = LongPressKey::from_keycode(code) {
        let (short, long) = key.actions(m);
        if long != HandleAction::Ignore && long != short {
            log_debug!(
                "{} key pressed. Further action depends on the key press duration.",
                key.name()
            );
            start_long_press(m, b, key);
        } else {
            button_pressed(m, b, key, false);
        }
    } else if code == KEY_ESC {
        let action = m.handle_secure_attention_key;
        if action == HandleAction::Ignore || !m[b].button_modifier_mask.is_secure_attention() {
            return;
        }
        log_debug!("Secure Attention Key sequence pressed.");
        let seat = m[b].seat.clone();
        let _ = manager_handle_action(m, InhibitWhat::empty(), action, true, true, seat.as_deref());
    } else {
        m[b].button_modifier_mask |= ButtonModifierMask::from_keycode(code);
    }
}

fn button_key_up(m: &mut Manager, b: ButtonId, code: u16) {
    if let Some(key) = LongPressKey::from_keycode(code) {
        // If the timer still runs that was no long press.
        if key.source(m).is_some() {
            stop_long_press(m, key);
            button_pressed(m, b, key, false);
        }
    } else {
        m[b].button_modifier_mask -= ButtonModifierMask::from_keycode(code);
    }
}

fn button_switch(m: &mut Manager, b: ButtonId, code: u16, on: bool) {
    let (message, id) = match (code, on) {
        (SW_LID, true) => ("Lid closed.", SD_MESSAGE_LID_CLOSED),
        (SW_LID, false) => ("Lid opened.", SD_MESSAGE_LID_OPENED),
        (SW_DOCK, true) => ("System docked.", SD_MESSAGE_SYSTEM_DOCKED),
        (SW_DOCK, false) => ("System undocked.", SD_MESSAGE_SYSTEM_UNDOCKED),
        _ => return,
    };
    log_struct!(LOG_INFO, ["MESSAGE_ID" => id], "{message}");

    if code == SW_DOCK {
        m[b].docked = on;
        return;
    }
    m[b].lid_closed = on;
    if on {
        let seat = m[b].seat.clone();
        button_lid_switch_handle_action(m, true, seat.as_deref());
        let _ = button_install_check_event_source(m, b);
    } else {
        let mut source = m[b].check_event_source.take();
        m.daemon.event.drop_source(&mut source);
    }
    manager_send_changed(m, &["LidClosed"]);
}

/// `_IOC(_IOC_READ, 'E', nr, len)`
fn evdev_read(fd: BorrowedFd<'_>, nr: u32, buffer: &mut [u8]) -> Result<usize> {
    let request = 2 << 30 | (buffer.len() as u64) << 16 | 0x45 << 8 | nr as u64;
    // SAFETY: the request says how long the buffer is.
    let r = unsafe { libc::ioctl(fd.as_raw_fd(), request as _, buffer.as_mut_ptr()) };
    Ok(Errno::result(r)? as usize)
}

fn evdev_read_bits(fd: BorrowedFd<'_>, nr: u32) -> Result<BitSet> {
    let mut bits = EMPTY;
    // SAFETY: a set of bits can be written byte by byte.
    let buffer =
        unsafe { std::slice::from_raw_parts_mut(bits.as_mut_ptr().cast(), size_of::<BitSet>()) };
    evdev_read(fd, nr, buffer)?;
    Ok(bits)
}

/// `EVIOCGBIT(type, ..)`: which events of a type there are, or which types for `EV_SYN`.
fn evdev_events(fd: BorrowedFd<'_>, type_: u16) -> Result<BitSet> {
    evdev_read_bits(fd, 0x20 + type_ as u32)
}

/// Whether it has a key or a switch we care for.
fn button_suitable(fd: BorrowedFd<'_>) -> Result<bool> {
    let types = evdev_events(fd, EV_SYN)?;

    if bitset_get(&types, EV_KEY) {
        let keys = evdev_events(fd, EV_KEY)?;
        let any = |l: &[u16]| l.iter().any(|k| bitset_get(&keys, *k));
        if any(&[KEY_POWER, KEY_POWER2, KEY_SLEEP, KEY_SUSPEND, KEY_RESTART]) {
            return Ok(true);
        }
        // The secure attention key.
        if any(&[KEY_LEFTSHIFT, KEY_RIGHTSHIFT])
            && any(&[KEY_LEFTCTRL, KEY_RIGHTCTRL])
            && any(&[KEY_LEFTALT, KEY_RIGHTALT])
            && any(&[KEY_ESC])
        {
            return Ok(true);
        }
    }

    if bitset_get(&types, EV_SW) {
        let switches = evdev_events(fd, EV_SW)?;
        return Ok(bitset_get(&switches, SW_LID) || bitset_get(&switches, SW_DOCK));
    }
    Ok(false)
}

fn button_initialize_modifier_mask(m: &mut Manager, b: ButtonId) -> Result {
    let button = &mut m[b];
    let fd = button.fd.as_ref().ok_or(Errno::EBADF)?.as_fd();
    // EVIOCGKEY
    let keys = evdev_read_bits(fd, 0x18).map_err(|e| {
        log_error_errno!(
            e,
            "Failed to initialize modifier mask on /dev/input/{}",
            button.name
        )
    })?;
    button.button_modifier_mask = KEYCODE_MODIFIERS
        .iter()
        .filter(|(k, _)| bitset_get(&keys, *k))
        .map(|(_, mask)| *mask)
        .collect();
    Ok(())
}

#[repr(C)]
struct InputMask {
    type_: u32,
    codes_size: u32,
    codes_ptr: u64,
}

nix::ioctl_write_ptr!(eviocsmask, b'E', 0x93, InputMask);

/// Has the kernel wake us up for these only.
fn button_set_mask(name: &str, fd: BorrowedFd<'_>) -> Result {
    let set = |type_: u16, codes: &[u16]| {
        let bits = bitset(codes);
        let mask = InputMask {
            type_: type_.into(),
            codes_size: size_of::<BitSet>() as u32,
            codes_ptr: bits.as_ptr() as u64,
        };
        // SAFETY: the kernel reads the structure, and the set it points to.
        unsafe { eviocsmask(fd.as_raw_fd(), &raw const mask) }.map(drop)
    };
    set(EV_SYN, &[EV_KEY, EV_SW]).map_err(|e| {
        // Old kernels do not know that.
        let old = matches!(e, Errno::ENOTTY | Errno::EOPNOTSUPP | Errno::EINVAL);
        let level = if old { LOG_DEBUG } else { LOG_WARNING };
        log_full_errno!(
            level,
            e,
            "Failed to set EV_SYN event mask on /dev/input/{name}"
        )
    })?;
    set(EV_KEY, &KEYS_INTERESTED).map_err(|e| {
        log_warning_errno!(e, "Failed to set EV_KEY event mask on /dev/input/{name}")
    })?;
    set(EV_SW, &[SW_LID, SW_DOCK])
        .map_err(|e| log_warning_errno!(e, "Failed to set EV_SW event mask on /dev/input/{name}"))
}

pub fn button_open(m: &mut Manager, b: ButtonId) -> Result {
    let mut source = m[b].io_event_source.take();
    m.daemon.event.drop_source(&mut source);
    if let Some(fd) = m[b].fd.take() {
        asynchronous_close(fd);
    }

    let p = format!("/dev/input/{}", m[b].name);
    let flags = OFlag::O_RDWR | OFlag::O_CLOEXEC | OFlag::O_NOCTTY | OFlag::O_NONBLOCK;
    let fd = open(p.as_str(), flags, Mode::empty())
        .map_err(|e| log_warning_errno!(e, "Failed to open {p}"))?;

    let r = (|| {
        let suitable = button_suitable(fd.as_fd()).map_err(|e| {
            log_warning_errno!(
                e,
                "Failed to determine whether input device {p} is relevant to us"
            )
        })?;
        if !suitable {
            log_debug!("Device {p} does not expose keys or switches relevant to us, ignoring.");
            return Err(Errno::EADDRNOTAVAIL);
        }
        let mut name = [0; 256];
        // EVIOCGNAME
        evdev_read(fd.as_fd(), 0x06, &mut name)
            .map_err(|e| log_error_errno!(e, "Failed to get input name for {p}"))?;
        let _ = button_set_mask(&m[b].name, fd.as_fd());

        let handler = Rc::new(move |m: &mut Manager, _, _| button_dispatch(m, b));
        let source = m
            .daemon
            .event
            .add_io(fd.as_raw_fd(), libc::EPOLLIN as u32, handler)
            .map_err(|e| log_error_errno!(e, "Failed to add button event for {p}"))?;
        m[b].io_event_source = Some(source);

        let name = name.split(|c| *c == 0).next().unwrap_or_default();
        log_info!(
            "Watching system buttons on {p} ({})",
            String::from_utf8_lossy(name)
        );
        Ok(())
    })();
    if let Err(e) = r {
        asynchronous_close(fd);
        return Err(e);
    }
    m[b].fd = Some(fd);
    button_initialize_modifier_mask(m, b)
}

pub fn button_check_switches(m: &mut Manager, b: ButtonId) -> Result {
    let fd = m[b].fd.as_ref().ok_or(Errno::EINVAL)?.as_fd();
    // EVIOCGSW
    let switches = evdev_read_bits(fd, 0x1b)?;
    m[b].lid_closed = bitset_get(&switches, SW_LID);
    m[b].docked = bitset_get(&switches, SW_DOCK);
    manager_send_changed(m, &["LidClosed"]);

    if m[b].lid_closed {
        let _ = button_install_check_event_source(m, b);
    }
    Ok(())
}
