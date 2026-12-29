//! `src/repart/repart-list-candidate-devices.c`

use crate::varlink::{Link, Service};
use sd_basic::json::json;
use sd_basic::{Errno, Result, log_error_errno};
use sd_device::{Device, DeviceAction, DeviceMonitor};
use sd_dissect::blockdev_list::{
    BlockDevListFlags, BlockDevListMatch, BlockDevice, blockdev_list,
    blockdev_list_get_root_devnos, blockdev_list_one,
};
use sd_event::HasEventLoop;
use sd_varlink::json::{self, DispatchField, Value, VariantType};
use std::cell::RefCell;
use std::os::fd::AsRawFd;
use std::rc::Rc;

use sd_varlink::{MethodFlags, dispatch_table};
fn send_remove(link: &Link, dev: &Device) -> Result {
    let Ok(node) = dev.devname() else {
        return Ok(());
    };
    link.notify(json!({"action": "remove", "node": node}))
}

fn device_to_json(d: &BlockDevice, with_action: bool) -> Value {
    let mut v = sd_basic::json::Map::new();
    // Older clients that just enumerate don't know this field.
    if with_action {
        v.insert("action".into(), "add".into());
    }
    v.insert("node".into(), d.node.clone().into());
    if !d.symlinks.is_empty() {
        v.insert("symlinks".into(), d.symlinks.clone().into());
    }
    for (name, number) in [("diskseq", d.diskseq), ("sizeBytes", d.size)] {
        if let Some(number) = number {
            v.insert(name.into(), number.into());
        }
    }
    for (name, text) in [
        ("model", &d.model),
        ("vendor", &d.vendor),
        ("subsystem", &d.subsystem),
    ] {
        if let Some(text) = text.as_ref().filter(|t| !t.is_empty()) {
            v.insert(name.into(), text.clone().into());
        }
    }
    v.into()
}

#[derive(Default)]
struct Parameters {
    ignore_root: bool,
    ignore_empty: bool,
    subscribe: bool,
}

/// Lets the client know about every change, until it is gone.
fn subscribe(s: &mut Service, link: &Link, flags: BlockDevListFlags) -> Result {
    let root = blockdev_list_get_root_devnos(flags);
    let mut monitor = DeviceMonitor::new()
        .map_err(|e| log_error_errno!(e, "Failed to allocate block device monitor"))?;
    monitor.set_description(Some("repart-candidate-devices"));
    monitor.filter_add_match_subsystem_devtype("block", None);
    monitor
        .start()
        .map_err(|e| log_error_errno!(e, "Failed to start block device monitor"))?;

    let fd = monitor.fd().as_raw_fd();
    let monitor = RefCell::new(monitor);
    let link = link.clone();
    s.event_loop()
        .add_io(
            fd,
            libc::EPOLLIN as u32,
            Rc::new(move |s: &mut Service, source, _| {
                let Ok(Some(dev)) = monitor.borrow_mut().receive() else {
                    return Ok(());
                };
                let Ok(action) = dev.action() else {
                    return Ok(());
                };
                let r = if action == DeviceAction::Remove {
                    send_remove(&link, &dev)
                } else {
                    // The device exists afterwards. What only fails a filter that may change, such as
                    // on size, is as good as gone for the client.
                    match blockdev_list_one(&dev, flags, root) {
                        BlockDevListMatch::No | BlockDevListMatch::Skipped => Ok(()),
                        BlockDevListMatch::Filtered(_) => send_remove(&link, &dev),
                        BlockDevListMatch::Yes(d) => link.notify(device_to_json(&d, true)),
                    }
                };
                if r == Err(Errno::ENOTCONN) {
                    s.event_loop().remove(source);
                    return Ok(());
                }
                let _ = link.flush();
                Ok(())
            }),
        )
        .map(drop)
        .map_err(|e| log_error_errno!(e, "Failed to attach block device monitor to event loop"))
}

pub fn vl_method_list_candidate_devices(
    s: &mut Service,
    link: &Link,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    const TABLE: &[DispatchField<Parameters>] = dispatch_table! { Parameters;
        "ignoreRoot", VariantType::Boolean, json::dispatch_bool, ignore_root, 0;
        "ignoreEmpty", VariantType::Boolean, json::dispatch_bool, ignore_empty, 0;
        "subscribe", VariantType::Boolean, json::dispatch_bool, subscribe, 0;
    };
    let mut p = Parameters::default();
    link.dispatch(parameters, TABLE, &mut p)?;

    let mut flags = BlockDevListFlags::SHOW_SYMLINKS
        | BlockDevListFlags::REQUIRE_PARTITION_SCANNING
        | BlockDevListFlags::IGNORE_RAMDISK
        | BlockDevListFlags::IGNORE_READ_ONLY
        | BlockDevListFlags::METADATA
        | BlockDevListFlags::DISKSEQ;
    flags.set(BlockDevListFlags::IGNORE_EMPTY, p.ignore_empty);
    flags.set(BlockDevListFlags::IGNORE_ROOT, p.ignore_root);

    if !p.subscribe {
        link.set_sentinel(Some("io.systemd.Repart.NoCandidateDevices"))?;
        for d in blockdev_list(flags) {
            link.reply(device_to_json(&d, false))?;
        }
        return Ok(());
    }

    // One request per connection
    if std::mem::replace(&mut link.userdata().data, true) {
        return Err(Errno::EBUSY);
    }
    // Before the enumeration, so that no event is lost. A device may be added twice therefore, which is
    // documented.
    subscribe(s, link, flags)?;
    link.defer();
    for d in blockdev_list(flags) {
        link.notify(device_to_json(&d, true))?;
    }
    // From here on it is about changes. The call stays open.
    link.notify(json!({"action": "ready"}))
}
