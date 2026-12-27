//! `src/login/logind-device.c`: devices that belong to a seat.

use sd_basic::Result;

use crate::logind::{DeviceId, Manager, SeatId, SessionId};
use crate::logind_seat::{seat_add_to_gc_queue, seat_has_master_device, seat_save};
use crate::logind_seat_dbus::seat_send_changed;
use crate::logind_session_device::session_device_free;

pub struct Device {
    pub sysfs: String,
    pub seat: Option<SeatId>,
    pub master: bool,

    /// Sessions that opened it, and by which number.
    pub session_devices: Vec<(SessionId, libc::dev_t)>,
}

pub fn device_new(m: &mut Manager, sysfs: &str, master: bool) -> Result<DeviceId> {
    m.devices.insert(Device {
        sysfs: sysfs.into(),
        seat: None,
        master,
        session_devices: Vec::new(),
    })
}

fn device_detach(m: &mut Manager, d: DeviceId) {
    let Some(s) = m[d].seat else { return };

    while let Some((session, dev)) = m[d].session_devices.first().copied() {
        session_device_free(m, session, dev);
    }

    m[s].devices.retain(|i| *i != d);
    m[d].seat = None;

    if !seat_has_master_device(m, s) {
        seat_add_to_gc_queue(m, s);
        seat_send_changed(m, s, &["CanGraphical"]);
    }
}

pub fn device_free(m: &mut Manager, d: DeviceId) {
    device_detach(m, d);
    m.devices.remove(d);
}

pub fn device_attach(m: &mut Manager, d: DeviceId, s: SeatId) {
    if m[d].seat == Some(s) {
        return;
    }
    device_detach(m, d);

    m[d].seat = Some(s);
    let had_master = seat_has_master_device(m, s);
    let master = m[d].master;

    // The masters come first, that is how seat_has_master_device() finds them.
    let position = if master {
        0
    } else {
        let devices = &m[s].devices;
        devices
            .iter()
            .position(|i| !m[*i].master)
            .map_or(devices.len(), |first| first + 1)
    };
    m[s].devices.insert(position, d);

    if !had_master && master && m[s].started {
        let _ = seat_save(m, s);
        seat_send_changed(m, s, &["CanGraphical"]);
    }
}
