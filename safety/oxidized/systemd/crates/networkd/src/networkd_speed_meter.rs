//! SpeedMeter=: asks for the statistics of all links now and then, to know how much traffic there is.

use sd_basic::time::USEC_PER_MSEC;
use sd_event::{Enabled, HasEventLoop, SourceId};
use sd_netlink::netlink_types_rtnl::*;

use crate::networkd_link::{LinkStats, link_get_by_index};
use crate::prelude::*;

pub const SPEED_METER_DEFAULT_TIME_INTERVAL: Usec = 10 * USEC_PER_SEC;
/// Every measurement wakes us up, so it should not happen too often.
pub const SPEED_METER_MINIMUM_TIME_INTERVAL: Usec = 100 * USEC_PER_MSEC;

fn process_message(m: &Manager, message: &Message) -> Result {
    if message.message_type() != RTM_NEWLINK {
        return Ok(());
    }
    let link = link_get_by_index(m, message.link_get_ifindex()?)?;
    link.stats_old.set(link.stats_new.get());

    // struct rtnl_link_stats64, whose size depends on the kernel, begins with the received and sent packets, followed by the bytes.
    let stats = message.read_data(IFLA_STATS64)?;
    let u64_at = |at: usize| -> Result<u64> {
        let bytes = stats.get(at..at + 8).and_then(|b| b.first_chunk());
        bytes.map(|b| u64::from_ne_bytes(*b)).ok_or(Errno::EBADMSG)
    };
    link.stats_new.set(LinkStats {
        rx_bytes: u64_at(16)?,
        tx_bytes: u64_at(24)?,
    });
    link.stats_updated.set(true);
    Ok(())
}

fn speed_meter_handler(m: &mut Manager, source: SourceId) -> Result {
    let now = m.event_loop().now(libc::CLOCK_MONOTONIC);
    let next = now + m.speed_meter_interval_usec;
    m.event_loop().set_time(source, next)?;

    m.speed_meter_usec_old = m.speed_meter_usec_new;
    m.speed_meter_usec_new = now;
    for link in m.links_by_index.values() {
        link.stats_updated.set(false);
    }

    let rtnl = m.rtnl()?;
    let reply = Message::new_link(&rtnl, RTM_GETLINK, 0).and_then(|mut req| {
        req.set_request_dump(true)?;
        rtnl.call_dump(&mut req, 0)
    });
    match reply {
        Ok(messages) => {
            for message in &messages {
                let _ = process_message(m, message);
            }
        }
        Err(e) => {
            log_warning_errno!(e, "Failed to call RTM_GETLINK, ignoring");
        }
    }
    Ok(())
}

#[expect(
    clippy::cast_precision_loss,
    reason = "a rate is an estimate, upstream calculates with double as well"
)]
pub fn link_get_bit_rates(m: &Manager, link: &Link) -> (u64, u64) {
    let interval = m
        .speed_meter_usec_new
        .saturating_sub(m.speed_meter_usec_old);
    if !m.use_speed_meter
        || m.speed_meter_usec_old == 0
        || !link.stats_updated.get()
        || interval == 0
    {
        return (u64::MAX, u64::MAX);
    }
    let seconds = interval as f64 / USEC_PER_SEC as f64;
    let (old, new) = (link.stats_old.get(), link.stats_new.get());
    // If the counter began anew, this is what C has.
    let rate = |old: u64, new: u64| {
        let bytes = if new > old {
            new - old
        } else {
            u64::MAX - (old - new)
        };
        (bytes as f64 / seconds) as u64
    };
    (
        rate(old.tx_bytes, new.tx_bytes),
        rate(old.rx_bytes, new.rx_bytes),
    )
}

pub fn manager_start_speed_meter(m: &mut Manager) -> Result {
    if !m.use_speed_meter {
        return Ok(());
    }
    let event = m.event_loop();
    let source = event.add_time(
        libc::CLOCK_MONOTONIC,
        0,
        0,
        Rc::new(|m, id, _| speed_meter_handler(m, id)),
    )?;
    event.set_enabled(source, Enabled::On)?;
    m.speed_meter_event_source = Some(source);
    Ok(())
}

#[cfg(test)]
#[path = "tests/networkd_speed_meter.rs"]
mod tests;
