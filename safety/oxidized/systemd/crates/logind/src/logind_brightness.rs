//! `src/login/logind-brightness.c`: setting the brightness of screens and LEDs.
//!
//! These devices are slow, and a write takes until they are done. So a child does that. While somebody moves a slider
//! there are many requests at once: only the last one that came in during a write is carried out after it, and each call
//! is answered once a value that is at least as new as its own is set.

use std::collections::hash_map::Entry;
use std::rc::Rc;

use sd_basic::pidref::PidRef;
use sd_basic::process_util::{ForkFlags, ForkResult, pidref_safe_fork};
use sd_basic::{Errno, Result, log_error_errno, log_warning_errno};
use sd_bus::{Error, Message};
use sd_daemon_shared::event_source::{ChildStatus, add_child};
use sd_device::{Device, log_device_error_errno};

use crate::logind::Manager;

pub struct BrightnessWriter {
    device: Device,
    brightness: u32,
    /// Whether `brightness` is to be written after the current write.
    again: bool,
    current_messages: Vec<Message>,
    pending_messages: Vec<Message>,
}

fn brightness_writer_reply(messages: Vec<Message>, r: Result) {
    for message in messages {
        let r = match r {
            Ok(()) => message.reply_method_return(&()),
            Err(e) => message.reply_method_error(&Error::from_errno(
                e,
                format!(
                    "Failed to write to brightness device: {}",
                    sd_basic::errno::strerror(e)
                ),
            )),
        };
        if let Err(e) = r {
            log_warning_errno!(e, "Failed to send method reply, ignoring");
        }
    }
}

fn on_brightness_writer_exit(m: &mut Manager, path: &str, status: ChildStatus) {
    let Some(w) = m.brightness_writers.get_mut(path) else {
        return;
    };

    let success = status.code == libc::CLD_EXITED && status.status == libc::EXIT_SUCCESS;
    let done = std::mem::take(&mut w.current_messages);
    let again = std::mem::take(&mut w.again);
    if again {
        w.current_messages = std::mem::take(&mut w.pending_messages);
    }
    brightness_writer_reply(done, if success { Ok(()) } else { Err(Errno::EPROTO) });

    let r = if again {
        brightness_writer_fork(m, path)
    } else {
        Ok(())
    };
    if (!again || r.is_err())
        && let Some(w) = m.brightness_writers.remove(path)
    {
        brightness_writer_reply(w.current_messages, r);
    }
}

fn brightness_writer_fork(m: &mut Manager, path: &str) -> Result {
    let w = m.brightness_writers.get(path).ok_or(Errno::ENOENT)?;
    let flags = ForkFlags::DEATHSIG_SIGKILL
        | ForkFlags::REARRANGE_STDIO
        | ForkFlags::CLOSE_ALL_FDS
        | ForkFlags::LOG
        | ForkFlags::REOPEN_LOG;
    let child = match pidref_safe_fork("(sd-bright)", flags)? {
        ForkResult::Child(_) => {
            let r = w
                .device
                .set_sysattr_value("brightness", Some(&w.brightness.to_string()));
            if let Err(e) = &r {
                log_device_error_errno!(&w.device, *e, "Failed to write brightness to device");
            }
            // SAFETY: nothing of the parent may be cleaned up here.
            unsafe {
                libc::_exit(if r.is_ok() {
                    libc::EXIT_SUCCESS
                } else {
                    libc::EXIT_FAILURE
                })
            }
        }
        ForkResult::Parent(child) => child,
    };

    let pid = child.pid;
    let path = path.to_owned();
    let handler = Rc::new(move |m: &mut Manager, _: &PidRef, status| {
        on_brightness_writer_exit(m, &path, status)
    });
    add_child(m, child, handler)
        .map(drop)
        .map_err(|e| log_error_errno!(e, "Failed to watch brightness writer child {pid}"))
}

/// `message` is answered when it is done, or right away with the error.
pub fn manager_write_brightness(
    m: &mut Manager,
    device: &Device,
    brightness: u32,
    message: &Message,
) -> Result {
    let messages = message.expect_reply().then(|| message.clone());
    let path = device.syspath();
    match m.brightness_writers.entry(path.clone()) {
        Entry::Occupied(mut existing) => {
            let w = existing.get_mut();
            w.pending_messages.extend(messages);
            w.brightness = brightness;
            w.again = true;
            return Ok(());
        }
        Entry::Vacant(entry) => entry.insert(BrightnessWriter {
            device: device.clone(),
            brightness,
            again: false,
            current_messages: messages.into_iter().collect(),
            pending_messages: Vec::new(),
        }),
    };
    brightness_writer_fork(m, &path).inspect_err(|_| {
        m.brightness_writers.remove(&path);
    })
}
