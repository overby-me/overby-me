//! `tc.c`: queueing disciplines and classes, what the kinds of them have in common, and all of their settings.

use sd_basic::conf_log_errno_field;
use sd_basic::parse_util::parse_size;

use self::cake::*;
use self::codel::*;
use self::drr::*;
use self::ets::*;
use self::fifo::*;
use self::fq::*;
use self::fq_codel::*;
use self::fq_pie::*;
use self::gred::*;
use self::hhf::*;
use self::htb::*;
use self::mq::*;
use self::multiq::*;
use self::netem::*;
use self::pie::*;
use self::qdisc::*;
use self::qfq::*;
use self::sfb::*;
use self::sfq::*;
use self::tbf::*;
use self::tclass::*;
use self::teql::*;
use crate::networkd_link::{link_check_ready, link_enter_failed, link_set_state};
use crate::prelude::*;

/// Defines the enum of all kinds of disciplines or classes. Each has a type for its parameters, which implements C's vtable.
macro_rules! define_kinds {
    ($(#[$meta:meta])* $enum:ident: $vtable:ident { $($kind:ident($parameters:ty),)+ }) => {
        $(#[$meta])*
        #[derive(Clone)]
        pub enum $enum {
            $($kind($parameters)),+
        }

        impl $enum {
            pub fn vtable(&self) -> &dyn $vtable {
                match self {
                    $(Self::$kind(p) => p),+
                }
            }

            pub fn vtable_mut(&mut self) -> &mut dyn $vtable {
                match self {
                    $(Self::$kind(p) => p),+
                }
            }
        }

        $(impl $crate::tc::Parameters<$enum> for $parameters {
            fn kind() -> Option<$enum> {
                Some($enum::$kind(Self::default()))
            }

            fn of(kind: &mut $enum) -> Option<&mut Self> {
                match kind {
                    $enum::$kind(p) => Some(p),
                    _ => None,
                }
            }
        })+
    };
}

mod cake;
mod codel;
mod drr;
mod ets;
mod fifo;
mod fq;
mod fq_codel;
mod fq_pie;
mod gred;
mod hhf;
mod htb;
mod mq;
mod multiq;
mod netem;
mod pie;
pub mod qdisc;
mod qfq;
mod sfb;
mod sfq;
mod tbf;
pub mod tc_util;
pub mod tclass;
mod teql;

/// The parameters of one kind of discipline or class, `K` is the enum of all of them. `Default` is what C has in `init()`.
pub trait Parameters<K>: Default {
    /// This kind, with the defaults.
    fn kind() -> Option<K>;
    /// The parameters, if it is this kind.
    fn of(kind: &mut K) -> Option<&mut Self>;
}

/// For a section that does not say which kind it is about.
impl<K> Parameters<K> for () {
    fn kind() -> Option<K> {
        None
    }

    fn of(_kind: &mut K) -> Option<&mut Self> {
        None
    }
}

pub fn link_request_traffic_control(m: &mut Manager, link: &Rc<Link>) -> Result {
    link.tc_configured.set(false);

    if let Some(network) = link.network() {
        for qdisc in network.qdiscs_by_section.values() {
            qdisc::link_request_qdisc(m, link, qdisc)
                .map_err(|e| log_link_warning_errno!(link, e, "Failed to request QDisc"))?;
        }
        for tclass in network.tclasses_by_section.values() {
            tclass::link_request_tclass(m, link, tclass)
                .map_err(|e| log_link_warning_errno!(link, e, "Failed to request TClass"))?;
        }
    }

    if link.tc_messages.get() == 0 {
        link.tc_configured.set(true);
        link_check_ready(m, link);
    } else {
        log_link_debug!(link, "Setting traffic control");
        link_set_state(m, link, LinkState::Configuring);
    }
    Ok(())
}

/// The rest of `qdisc_handler()` and `tclass_handler()`.
fn traffic_control_handler(
    m: &mut Manager,
    message: &mut Message,
    req: &Rc<Request>,
    error_message: &str,
) -> Result {
    let Some(link) = req.link() else {
        return Ok(());
    };
    if let Err(e) = message.errno()
        && e != Errno::EEXIST
    {
        log_link_message_error_errno!(link, message, e, "{error_message}");
        link_enter_failed(m, link);
        return Ok(());
    }

    if link.tc_messages.get() == 0 {
        log_link_debug!(link, "Traffic control configured");
        link.tc_configured.set(true);
        link_check_ready(m, link);
    }
    Ok(())
}

/// Why a value is refused, which the message about it depends on.
enum Refused {
    Unparsable(Errno),
    Invalid,
    TooLarge,
}

impl From<Errno> for Refused {
    fn from(e: Errno) -> Self {
        Self::Unparsable(e)
    }
}

/// Parses a value, or resets it to the default if it is empty. Returns whether that was possible: if not, the section is invalid.
fn parse_setting<T, E: Into<Refused>>(
    c: &ParseContext<'_>,
    data: &mut T,
    default: T,
    parse: impl FnOnce(&str) -> std::result::Result<T, E>,
) -> bool {
    let parsed = if c.rvalue.is_empty() {
        Ok(default)
    } else {
        parse(c.rvalue).map_err(Into::into)
    };
    let (what, why, error) = match parsed {
        Ok(value) => {
            *data = value;
            return true;
        }
        Err(Refused::Unparsable(e)) => ("Failed to parse", "", Some(e)),
        Err(Refused::Invalid) => ("Invalid", "", None),
        Err(Refused::TooLarge) => ("Specified", " is too large", None),
    };
    conf_log_errno_field!(
        c,
        LOG_WARNING,
        error,
        "{what} '{}='{why}, ignoring assignment: {}",
        c.lvalue,
        c.rvalue
    );
    false
}

/// A number of bytes that fits into 32 bits.
fn parse_size_u32(s: &str) -> std::result::Result<u32, Refused> {
    u32::try_from(parse_size(s, 1024)?)
        .ok()
        .ok_or(Refused::Invalid)
}

/// A rate in bits per second, which the kernel wants in bytes.
fn parse_rate(s: &str) -> Result<u64> {
    Ok(parse_size(s, 1000)? / 8)
}

/// Drops the section because of what `message` says.
fn section_error(section: &ConfigSection, name: &str, message: &str) -> Errno {
    let ConfigSection { filename, line } = section;
    log_warning!("{filename}: {message} Ignoring [{name}] section from line {line}.");
    Errno::EINVAL
}

sd_basic::config_items! {
    /// The settings of all sections about disciplines and classes.
    pub fn network_items(network: &mut Network) {
        "QDisc.Parent": config_parse_qdisc_parent::<()>;
        "QDisc.Handle": config_parse_qdisc_handle::<()>;
        "BFIFO.Parent": config_parse_qdisc_parent::<Bfifo>;
        "BFIFO.Handle": config_parse_qdisc_handle::<Bfifo>;
        "BFIFO.LimitBytes": config_parse_bfifo_size;
        "CAKE.Parent": config_parse_qdisc_parent::<CommonApplicationsKeptEnhanced>;
        "CAKE.Handle": config_parse_qdisc_handle::<CommonApplicationsKeptEnhanced>;
        "CAKE.Bandwidth": config_parse_cake_bandwidth;
        "CAKE.AutoRateIngress": config_parse_cake_tristate;
        "CAKE.OverheadBytes": config_parse_cake_overhead;
        "CAKE.MPUBytes": config_parse_cake_mpu;
        "CAKE.CompensationMode": config_parse_cake_compensation_mode;
        "CAKE.UseRawPacketSize": config_parse_cake_tristate;
        "CAKE.FlowIsolationMode": config_parse_cake_flow_isolation_mode;
        "CAKE.NAT": config_parse_cake_tristate;
        "CAKE.PriorityQueueingPreset": config_parse_cake_priority_queueing_preset;
        "CAKE.FirewallMark": config_parse_cake_fwmark;
        "CAKE.Wash": config_parse_cake_tristate;
        "CAKE.SplitGSO": config_parse_cake_tristate;
        "CAKE.RTTSec": config_parse_cake_rtt;
        "CAKE.AckFilter": config_parse_cake_ack_filter;
        "ControlledDelay.Parent": config_parse_qdisc_parent::<ControlledDelay>;
        "ControlledDelay.Handle": config_parse_qdisc_handle::<ControlledDelay>;
        "ControlledDelay.PacketLimit": config_parse_codel_u32;
        "ControlledDelay.TargetSec": config_parse_codel_usec;
        "ControlledDelay.IntervalSec": config_parse_codel_usec;
        "ControlledDelay.CEThresholdSec": config_parse_codel_usec;
        "ControlledDelay.ECN": config_parse_codel_bool;
        "DeficitRoundRobinScheduler.Parent": config_parse_qdisc_parent::<DeficitRoundRobinScheduler>;
        "DeficitRoundRobinScheduler.Handle": config_parse_qdisc_handle::<DeficitRoundRobinScheduler>;
        "DeficitRoundRobinSchedulerClass.Parent": config_parse_tclass_parent::<DeficitRoundRobinSchedulerClass>;
        "DeficitRoundRobinSchedulerClass.ClassId": config_parse_tclass_classid::<DeficitRoundRobinSchedulerClass>;
        "DeficitRoundRobinSchedulerClass.QuantumBytes": config_parse_drr_size;
        "EnhancedTransmissionSelection.Parent": config_parse_qdisc_parent::<EnhancedTransmissionSelection>;
        "EnhancedTransmissionSelection.Handle": config_parse_qdisc_handle::<EnhancedTransmissionSelection>;
        "EnhancedTransmissionSelection.Bands": config_parse_ets_u8;
        "EnhancedTransmissionSelection.StrictBands": config_parse_ets_u8;
        "EnhancedTransmissionSelection.QuantumBytes": config_parse_ets_quanta;
        "EnhancedTransmissionSelection.PriorityMap": config_parse_ets_prio;
        "PFIFO.Parent": config_parse_qdisc_parent::<Pfifo>;
        "PFIFO.Handle": config_parse_qdisc_handle::<Pfifo>;
        "PFIFO.PacketLimit": config_parse_pfifo_size;
        "PFIFOFast.Parent": config_parse_qdisc_parent::<PfifoFast>;
        "PFIFOFast.Handle": config_parse_qdisc_handle::<PfifoFast>;
        "PFIFOHeadDrop.Parent": config_parse_qdisc_parent::<PfifoHeadDrop>;
        "PFIFOHeadDrop.Handle": config_parse_qdisc_handle::<PfifoHeadDrop>;
        "PFIFOHeadDrop.PacketLimit": config_parse_pfifo_head_drop_size;
        "QuickFairQueueing.Parent": config_parse_qdisc_parent::<QuickFairQueueing>;
        "QuickFairQueueing.Handle": config_parse_qdisc_handle::<QuickFairQueueing>;
        "QuickFairQueueingClass.Parent": config_parse_tclass_parent::<QuickFairQueueingClass>;
        "QuickFairQueueingClass.ClassId": config_parse_tclass_classid::<QuickFairQueueingClass>;
        "QuickFairQueueingClass.Weight": config_parse_qfq_weight;
        "QuickFairQueueingClass.MaxPacketBytes": config_parse_qfq_max_packet;
        "FairQueueing.Parent": config_parse_qdisc_parent::<FairQueueing>;
        "FairQueueing.Handle": config_parse_qdisc_handle::<FairQueueing>;
        "FairQueueing.PacketLimit": config_parse_fq_u32;
        "FairQueueing.FlowLimit": config_parse_fq_u32;
        "FairQueueing.QuantumBytes": config_parse_fq_size;
        "FairQueueing.InitialQuantumBytes": config_parse_fq_size;
        "FairQueueing.MaximumRate": config_parse_fq_max_rate;
        "FairQueueing.Buckets": config_parse_fq_u32;
        "FairQueueing.OrphanMask": config_parse_fq_u32;
        "FairQueueing.Pacing": config_parse_fq_bool;
        "FairQueueing.CEThresholdSec": config_parse_fq_usec;
        "FairQueueingControlledDelay.Parent": config_parse_qdisc_parent::<FairQueueingControlledDelay>;
        "FairQueueingControlledDelay.Handle": config_parse_qdisc_handle::<FairQueueingControlledDelay>;
        "FairQueueingControlledDelay.PacketLimit": config_parse_fq_codel_u32;
        "FairQueueingControlledDelay.MemoryLimitBytes": config_parse_fq_codel_size;
        "FairQueueingControlledDelay.Flows": config_parse_fq_codel_u32;
        "FairQueueingControlledDelay.QuantumBytes": config_parse_fq_codel_size;
        "FairQueueingControlledDelay.TargetSec": config_parse_fq_codel_usec;
        "FairQueueingControlledDelay.IntervalSec": config_parse_fq_codel_usec;
        "FairQueueingControlledDelay.CEThresholdSec": config_parse_fq_codel_usec;
        "FairQueueingControlledDelay.ECN": config_parse_fq_codel_bool;
        "FlowQueuePIE.Parent": config_parse_qdisc_parent::<FlowQueuePie>;
        "FlowQueuePIE.Handle": config_parse_qdisc_handle::<FlowQueuePie>;
        "FlowQueuePIE.PacketLimit": config_parse_fq_pie_packet_limit;
        "GenericRandomEarlyDetection.Parent": config_parse_qdisc_parent::<GenericRandomEarlyDetection>;
        "GenericRandomEarlyDetection.Handle": config_parse_qdisc_handle::<GenericRandomEarlyDetection>;
        "GenericRandomEarlyDetection.VirtualQueues": config_parse_gred_u32;
        "GenericRandomEarlyDetection.DefaultVirtualQueue": config_parse_gred_u32;
        "GenericRandomEarlyDetection.GenericRIO": config_parse_gred_bool;
        "HeavyHitterFilter.Parent": config_parse_qdisc_parent::<HeavyHitterFilter>;
        "HeavyHitterFilter.Handle": config_parse_qdisc_handle::<HeavyHitterFilter>;
        "HeavyHitterFilter.PacketLimit": config_parse_hhf_packet_limit;
        "HierarchyTokenBucket.Parent": config_parse_qdisc_parent::<HierarchyTokenBucket>;
        "HierarchyTokenBucket.Handle": config_parse_qdisc_handle::<HierarchyTokenBucket>;
        "HierarchyTokenBucket.DefaultClass": config_parse_htb_default_class;
        "HierarchyTokenBucket.RateToQuantum": config_parse_htb_u32;
        "HierarchyTokenBucketClass.Parent": config_parse_tclass_parent::<HierarchyTokenBucketClass>;
        "HierarchyTokenBucketClass.ClassId": config_parse_tclass_classid::<HierarchyTokenBucketClass>;
        "HierarchyTokenBucketClass.Priority": config_parse_htb_class_u32;
        "HierarchyTokenBucketClass.QuantumBytes": config_parse_htb_class_size;
        "HierarchyTokenBucketClass.MTUBytes": config_parse_htb_class_size;
        "HierarchyTokenBucketClass.OverheadBytes": config_parse_htb_class_size;
        "HierarchyTokenBucketClass.Rate": config_parse_htb_class_rate;
        "HierarchyTokenBucketClass.CeilRate": config_parse_htb_class_rate;
        "HierarchyTokenBucketClass.BufferBytes": config_parse_htb_class_size;
        "HierarchyTokenBucketClass.CeilBufferBytes": config_parse_htb_class_size;
        "ClassfulMultiQueueing.Parent": config_parse_qdisc_parent::<ClassfulMultiQueueing>;
        "ClassfulMultiQueueing.Handle": config_parse_qdisc_handle::<ClassfulMultiQueueing>;
        "BandMultiQueueing.Parent": config_parse_qdisc_parent::<BandMultiQueueing>;
        "BandMultiQueueing.Handle": config_parse_qdisc_handle::<BandMultiQueueing>;
        "NetworkEmulator.Parent": config_parse_qdisc_parent::<NetworkEmulator>;
        "NetworkEmulator.Handle": config_parse_qdisc_handle::<NetworkEmulator>;
        "NetworkEmulator.DelaySec": config_parse_netem_delay;
        "NetworkEmulator.DelayJitterSec": config_parse_netem_delay;
        "NetworkEmulator.LossRate": config_parse_netem_rate;
        "NetworkEmulator.DuplicateRate": config_parse_netem_rate;
        "NetworkEmulator.PacketLimit": config_parse_netem_packet_limit;
        "PIE.Parent": config_parse_qdisc_parent::<ProportionalIntegralControllerEnhanced>;
        "PIE.Handle": config_parse_qdisc_handle::<ProportionalIntegralControllerEnhanced>;
        "PIE.PacketLimit": config_parse_pie_packet_limit;
        "StochasticFairBlue.Parent": config_parse_qdisc_parent::<StochasticFairBlue>;
        "StochasticFairBlue.Handle": config_parse_qdisc_handle::<StochasticFairBlue>;
        "StochasticFairBlue.PacketLimit": config_parse_sfb_u32;
        "StochasticFairnessQueueing.Parent": config_parse_qdisc_parent::<StochasticFairnessQueueing>;
        "StochasticFairnessQueueing.Handle": config_parse_qdisc_handle::<StochasticFairnessQueueing>;
        "StochasticFairnessQueueing.PerturbPeriodSec": config_parse_sfq_perturb_period;
        "TokenBucketFilter.Parent": config_parse_qdisc_parent::<TokenBucketFilter>;
        "TokenBucketFilter.Handle": config_parse_qdisc_handle::<TokenBucketFilter>;
        "TokenBucketFilter.Rate": config_parse_tbf_rate;
        "TokenBucketFilter.BurstBytes": config_parse_tbf_size;
        "TokenBucketFilter.LimitBytes": config_parse_tbf_size;
        "TokenBucketFilter.MTUBytes": config_parse_tbf_size;
        "TokenBucketFilter.MPUBytes": config_parse_tbf_size;
        "TokenBucketFilter.PeakRate": config_parse_tbf_rate;
        "TokenBucketFilter.LatencySec": config_parse_tbf_latency;
        "TrivialLinkEqualizer.Parent": config_parse_qdisc_parent::<TrivialLinkEqualizer>;
        "TrivialLinkEqualizer.Handle": config_parse_qdisc_handle::<TrivialLinkEqualizer>;
        "TrivialLinkEqualizer.Id": config_parse_teql_id;
        "TrafficControlQueueingDiscipline.Parent": config_parse_qdisc_parent::<()>;
        "TrafficControlQueueingDiscipline.NetworkEmulatorDelaySec": config_parse_netem_delay;
        "TrafficControlQueueingDiscipline.NetworkEmulatorDelayJitterSec": config_parse_netem_delay;
        "TrafficControlQueueingDiscipline.NetworkEmulatorLossRate": config_parse_netem_rate;
        "TrafficControlQueueingDiscipline.NetworkEmulatorDuplicateRate": config_parse_netem_rate;
        "TrafficControlQueueingDiscipline.NetworkEmulatorPacketLimit": config_parse_netem_packet_limit;
        "FairQueueing.Quantum": config_parse_fq_size;
        "FairQueueing.InitialQuantum": config_parse_fq_size;
        "FairQueueingControlledDelay.MemoryLimit": config_parse_fq_codel_size;
        "FairQueueingControlledDelay.Quantum": config_parse_fq_codel_size;
        "TokenBucketFilter.Burst": config_parse_tbf_size;
        "TokenBucketFilter.LimitSize": config_parse_tbf_size;
    }
}

#[cfg(test)]
#[path = "../tests/tc.rs"]
pub mod tests;
