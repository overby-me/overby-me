//! `networkd-can.c`: the settings of CAN interfaces.

use sd_basic::conf_log_errno_field;
use sd_basic::conf_parser::{config_parse_permille, config_parse_uint32};
use sd_basic::parse_util::{parse_boolean, parse_size, safe_atou16};
use sd_basic::time::{Nsec, USEC_PER_MSEC, format_timespan, parse_nsec, parse_sec};
use sd_netlink::linux::*;
use sd_netlink::netlink_types_rtnl::*;

use crate::prelude::*;

const CAN_TERMINATION_DEFAULT_OHM_VALUE: u16 = 120;

/// The settings of one phase of a frame, `data` or the empty string for the arbitration phase.
struct BitTiming {
    data: &'static str,
    bitrate: u32,
    sample_point: u32,
    time_quanta_ns: Nsec,
    propagation_segment: u32,
    phase_buffer_segment_1: u32,
    phase_buffer_segment_2: u32,
    sync_jump_width: u32,
}

impl BitTiming {
    fn append(&self, link: &Link, message: &mut Message, attr_type: u16) -> Result {
        let Self {
            data,
            bitrate,
            sample_point,
            ..
        } = self;
        // struct can_bittiming
        let bt = if *bitrate > 0 {
            log_link_debug!(link, "Setting {data}bitrate = {bitrate} bit/s");
            if *sample_point > 0 {
                log_link_debug!(
                    link,
                    "Setting {data}sample point = {}.{}%",
                    sample_point / 10,
                    sample_point % 10
                );
            } else {
                log_link_debug!(link, "Using default {data}sample point");
            }
            [*bitrate, *sample_point, 0, 0, 0, 0, self.sync_jump_width, 0]
        } else if self.time_quanta_ns > 0 {
            let tq = self.time_quanta_ns as u32;
            log_link_debug!(link, "Setting {data}time quanta = {tq} nsec");
            let segments = [
                self.propagation_segment,
                self.phase_buffer_segment_1,
                self.phase_buffer_segment_2,
            ];
            [
                0,
                0,
                tq,
                segments[0],
                segments[1],
                segments[2],
                self.sync_jump_width,
                0,
            ]
        } else {
            return Ok(());
        };
        message.append_data(attr_type, bt.map(u32::to_ne_bytes).as_flattened())
    }
}

pub fn can_set_netlink_message(link: &Rc<Link>, message: &mut Message) -> Result {
    let network = link.network().ok_or(Errno::EINVAL)?;

    message.open_container(IFLA_LINKINFO)?;
    message.open_container_union(IFLA_INFO_DATA, link.kind.as_deref().ok_or(Errno::EINVAL)?)?;

    BitTiming {
        data: "",
        bitrate: network.can_bitrate,
        sample_point: network.can_sample_point,
        time_quanta_ns: network.can_time_quanta_ns,
        propagation_segment: network.can_propagation_segment,
        phase_buffer_segment_1: network.can_phase_buffer_segment_1,
        phase_buffer_segment_2: network.can_phase_buffer_segment_2,
        sync_jump_width: network.can_sync_jump_width,
    }
    .append(link, message, IFLA_CAN_BITTIMING)?;
    BitTiming {
        data: "data ",
        bitrate: network.can_data_bitrate,
        sample_point: network.can_data_sample_point,
        time_quanta_ns: network.can_data_time_quanta_ns,
        propagation_segment: network.can_data_propagation_segment,
        phase_buffer_segment_1: network.can_data_phase_buffer_segment_1,
        phase_buffer_segment_2: network.can_data_phase_buffer_segment_2,
        sync_jump_width: network.can_data_sync_jump_width,
    }
    .append(link, message, IFLA_CAN_DATA_BITTIMING)?;

    let restart_ms = match network.can_restart_us {
        USEC_INFINITY => 0,
        usec => usec.div_ceil(USEC_PER_MSEC) as u32,
    };
    log_link_debug!(
        link,
        "Setting restart = {}",
        format_timespan(Usec::from(restart_ms) * USEC_PER_MSEC, USEC_PER_MSEC)
    );
    message.append_u32(IFLA_CAN_RESTART_MS, restart_ms)?;

    if network.can_control_mode_mask != 0 {
        // struct can_ctrlmode
        let cm = [
            network.can_control_mode_mask,
            network.can_control_mode_flags,
        ];
        message.append_data(IFLA_CAN_CTRLMODE, cm.map(u32::to_ne_bytes).as_flattened())?;
    }

    if network.can_termination_set {
        log_link_debug!(
            link,
            "Setting can-termination to '{}'.",
            network.can_termination
        );
        message.append_u16(IFLA_CAN_TERMINATION, network.can_termination)?;
    }

    message.close_container()?;
    message.close_container()
}

pub fn config_parse_can_bitrate(c: &ParseContext<'_>, data: &mut u32) -> Result<bool> {
    match parse_size(c.rvalue, 1000).map(u32::try_from) {
        Ok(Ok(bitrate)) if bitrate > 0 => {
            *data = bitrate;
            return Ok(true);
        }
        // The kernel has 32 bits for it.
        Ok(_) => conf_log!(
            c,
            LOG_WARNING,
            "Bit rate out of permitted range 1...4294967295"
        ),
        Err(e) => {
            conf_log_errno!(
                c,
                LOG_WARNING,
                e,
                "Failed to parse can bitrate '{}', ignoring",
                c.rvalue
            );
        }
    }
    Ok(false)
}

pub fn config_parse_can_time_quanta(c: &ParseContext<'_>, data: &mut Nsec) -> Result<bool> {
    match parse_nsec(c.rvalue) {
        Ok(tq) if (1..=u32::MAX.into()).contains(&tq) => {
            *data = tq;
            return Ok(true);
        }
        Ok(_) => conf_log!(
            c,
            LOG_WARNING,
            "Time quanta out of permitted range 1...4294967295"
        ),
        Err(e) => {
            conf_log_errno!(
                c,
                LOG_WARNING,
                e,
                "Failed to parse can time quanta '{}', ignoring",
                c.rvalue
            );
        }
    }
    Ok(false)
}

pub fn config_parse_can_restart_usec(c: &ParseContext<'_>, data: &mut Usec) -> Result<bool> {
    match parse_sec(c.rvalue) {
        Ok(usec) if usec == USEC_INFINITY || usec.div_ceil(USEC_PER_MSEC) <= u32::MAX.into() => {
            *data = usec;
            return Ok(true);
        }
        Ok(_) => {
            conf_log!(
                c,
                LOG_WARNING,
                "CAN RestartSec= must be in the range 0...{}ms, ignoring: {}",
                u32::MAX,
                c.rvalue
            )
        }
        Err(e) => {
            conf_log_errno!(
                c,
                LOG_WARNING,
                e,
                "Failed to parse CAN restart sec '{}', ignoring",
                c.rvalue
            );
        }
    }
    Ok(false)
}

/// `ltype` is the flag of the mode.
pub fn config_parse_can_control_mode(c: &ParseContext<'_>, network: &mut Network) -> Result<bool> {
    let mask = c.ltype as u32;
    let mode = match c.rvalue {
        "" => None,
        rvalue => match parse_boolean(rvalue) {
            Ok(b) => Some(b),
            Err(e) => {
                conf_log_errno_field!(
                    c,
                    LOG_WARNING,
                    e,
                    "Failed to parse CAN control mode '{}', ignoring: {rvalue}",
                    c.lvalue
                );
                return Ok(false);
            }
        },
    };
    let set = |bits: &mut u32, on: bool| *bits = if on { *bits | mask } else { *bits & !mask };
    set(&mut network.can_control_mode_mask, mode.is_some());
    set(&mut network.can_control_mode_flags, mode == Some(true));
    Ok(true)
}

/// In ohm, or a boolean.
pub fn config_parse_can_termination(c: &ParseContext<'_>, network: &mut Network) -> Result<bool> {
    if c.rvalue.is_empty() {
        network.can_termination_set = false;
        return Ok(true);
    }

    // Numbers first: 1 is one ohm, not true. There is no conflict about 0, which means no resistor.
    let boolean = |s| {
        parse_boolean(s).map(|b| {
            if b {
                CAN_TERMINATION_DEFAULT_OHM_VALUE
            } else {
                0
            }
        })
    };
    match safe_atou16(c.rvalue).or_else(|_| boolean(c.rvalue)) {
        Ok(termination) => {
            network.can_termination = termination;
            network.can_termination_set = true;
            Ok(true)
        }
        Err(e) => {
            conf_log_errno_field!(
                c,
                LOG_WARNING,
                e,
                "Failed to parse CAN termination value, ignoring: {}",
                c.rvalue
            );
            Ok(false)
        }
    }
}

sd_basic::config_items! {
    /// The settings of [CAN].
    pub fn network_items(n: &mut Network) {
        "CAN.BitRate": config_parse_can_bitrate => n.can_bitrate;
        "CAN.SamplePoint": config_parse_permille => n.can_sample_point;
        "CAN.TimeQuantaNSec": config_parse_can_time_quanta => n.can_time_quanta_ns;
        "CAN.PropagationSegment": config_parse_uint32 => n.can_propagation_segment;
        "CAN.PhaseBufferSegment1": config_parse_uint32 => n.can_phase_buffer_segment_1;
        "CAN.PhaseBufferSegment2": config_parse_uint32 => n.can_phase_buffer_segment_2;
        "CAN.SyncJumpWidth": config_parse_uint32 => n.can_sync_jump_width;
        "CAN.DataBitRate": config_parse_can_bitrate => n.can_data_bitrate;
        "CAN.DataSamplePoint": config_parse_permille => n.can_data_sample_point;
        "CAN.DataTimeQuantaNSec": config_parse_can_time_quanta => n.can_data_time_quanta_ns;
        "CAN.DataPropagationSegment": config_parse_uint32 => n.can_data_propagation_segment;
        "CAN.DataPhaseBufferSegment1": config_parse_uint32 => n.can_data_phase_buffer_segment_1;
        "CAN.DataPhaseBufferSegment2": config_parse_uint32 => n.can_data_phase_buffer_segment_2;
        "CAN.DataSyncJumpWidth": config_parse_uint32 => n.can_data_sync_jump_width;
        "CAN.RestartSec": config_parse_can_restart_usec => n.can_restart_us;
        "CAN.Loopback": config_parse_can_control_mode, CAN_CTRLMODE_LOOPBACK as i32;
        "CAN.ListenOnly": config_parse_can_control_mode, CAN_CTRLMODE_LISTENONLY as i32;
        "CAN.TripleSampling": config_parse_can_control_mode, CAN_CTRLMODE_3_SAMPLES as i32;
        "CAN.OneShot": config_parse_can_control_mode, CAN_CTRLMODE_ONE_SHOT as i32;
        "CAN.BusErrorReporting": config_parse_can_control_mode, CAN_CTRLMODE_BERR_REPORTING as i32;
        "CAN.FDMode": config_parse_can_control_mode, CAN_CTRLMODE_FD as i32;
        "CAN.PresumeACK": config_parse_can_control_mode, CAN_CTRLMODE_PRESUME_ACK as i32;
        "CAN.FDNonISO": config_parse_can_control_mode, CAN_CTRLMODE_FD_NON_ISO as i32;
        "CAN.ClassicDataLengthCode": config_parse_can_control_mode, CAN_CTRLMODE_CC_LEN8_DLC as i32;
        "CAN.Termination": config_parse_can_termination;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::networkd_link::link_alloc;
    use crate::networkd_manager::manager_new;
    use crate::tc::tests::namespace::network;

    fn message(text: &str) -> Message {
        let m = manager_new(true).unwrap();
        let link = Rc::new(link_alloc(
            1,
            ARPHRD_CAN,
            "can0",
            Some("can".into()),
            String::new(),
        ));
        *link.network_cell.borrow_mut() = Some(Rc::new(network(&m, &format!("[CAN]\n{text}"))));
        let nl = Netlink::open().unwrap();
        let mut message = Message::new_link(&nl, RTM_NEWLINK, 1).unwrap();
        can_set_netlink_message(&link, &mut message).unwrap();
        message.rewind(&nl).unwrap();
        message.enter_container(IFLA_LINKINFO).unwrap();
        assert_eq!(message.read_string(IFLA_INFO_KIND).as_deref(), Ok("can"));
        message.enter_container(IFLA_INFO_DATA).unwrap();
        message
    }

    fn numbers(message: &Message, attr_type: u16) -> Vec<u32> {
        let data = message.read_data(attr_type).unwrap();
        data.as_chunks()
            .0
            .iter()
            .map(|b| u32::from_ne_bytes(*b))
            .collect()
    }

    #[test]
    fn messages() {
        let m = message(
            "BitRate=250K\nSamplePoint=87.5%\nSyncJumpWidth=2\nDataBitRate=2M\nRestartSec=100ms\nTermination=yes\n\
             FDMode=yes\nLoopback=no\nOneShot=yes\nOneShot=\n",
        );
        assert_eq!(
            numbers(&m, IFLA_CAN_BITTIMING),
            [250_000, 875, 0, 0, 0, 0, 2, 0]
        );
        assert_eq!(
            numbers(&m, IFLA_CAN_DATA_BITTIMING),
            [2_000_000, 0, 0, 0, 0, 0, 0, 0]
        );
        assert_eq!(m.read_u32(IFLA_CAN_RESTART_MS), Ok(100));
        assert_eq!(
            numbers(&m, IFLA_CAN_CTRLMODE),
            [CAN_CTRLMODE_FD | CAN_CTRLMODE_LOOPBACK, CAN_CTRLMODE_FD]
        );
        assert_eq!(m.read_u16(IFLA_CAN_TERMINATION), Ok(120));

        let m = message(
            "TimeQuantaNSec=125ns\nPropagationSegment=6\nPhaseBufferSegment1=7\nPhaseBufferSegment2=2\nSyncJumpWidth=1\n\
             DataTimeQuantaNSec=25ns\nDataPropagationSegment=1\nDataPhaseBufferSegment1=2\nDataPhaseBufferSegment2=3\n\
             DataSyncJumpWidth=4\nRestartSec=infinity\nTermination=1\n",
        );
        assert_eq!(numbers(&m, IFLA_CAN_BITTIMING), [0, 0, 125, 6, 7, 2, 1, 0]);
        assert_eq!(
            numbers(&m, IFLA_CAN_DATA_BITTIMING),
            [0, 0, 25, 1, 2, 3, 4, 0]
        );
        assert_eq!(m.read_u32(IFLA_CAN_RESTART_MS), Ok(0));
        // One ohm, not a boolean.
        assert_eq!(m.read_u16(IFLA_CAN_TERMINATION), Ok(1));

        // Values that are out of range are ignored, so that nothing is set but the time to restart.
        let m = message(
            "BitRate=0\nBitRate=5G\nTimeQuantaNSec=0\nTimeQuantaNSec=5s\nRestartSec=50d\nTermination=x\nFDMode=x\n\
             Termination=60\nTermination=\n",
        );
        assert_eq!(m.max_attribute(), IFLA_CAN_RESTART_MS);
        assert_eq!(m.read_u32(IFLA_CAN_RESTART_MS), Ok(0));
        assert_eq!(m.read_data(IFLA_CAN_BITTIMING), Err(Errno::ENODATA));
        assert_eq!(m.read_data(IFLA_CAN_CTRLMODE), Err(Errno::ENODATA));
    }
}
