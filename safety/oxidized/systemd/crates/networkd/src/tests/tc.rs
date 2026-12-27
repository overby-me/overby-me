//! The configurations and expectations about tc are those of test/test-network/systemd-networkd-tests.py.

use sd_netlink::linux::{TC_H_CLSACT, TC_H_ROOT};
use sd_netlink::netlink_types_rtnl::*;
use sd_netlink::netlink_util::rtattr_iter;

use super::tc_util::{parse_handle, parse_tc_percent, tc_time_to_tick};
use super::*;
use crate::networkd_manager::manager_new;

#[path = "namespace.rs"]
pub mod namespace;

use namespace::{Namespace, link, network, settle, wait_until};

const CAKE: &str = "\
[CAKE]
Parent=root
Handle=3a
Bandwidth=500M
AutoRateIngress=yes
OverheadBytes=128
MPUBytes=20
CompensationMode=atm
UseRawPacketSize=yes
FlowIsolationMode=dual-dst-host
NAT=yes
PriorityQueueingPreset=diffserv8
FirewallMark=0xff00
Wash=yes
SplitGSO=yes
RTTSec=1sec
AckFilter=aggressive
";

const CODEL: &str = "\
[ControlledDelay]
Parent=root
Handle=0033
PacketLimit=2000
TargetSec=10ms
IntervalSec=50ms
ECN=yes
CEThresholdSec=100ms
";

const DRR: &str = "\
[DeficitRoundRobinScheduler]
Parent=root
Handle=0002

[DeficitRoundRobinSchedulerClass]
Parent=root
ClassId=0002:0030
QuantumBytes=2000
";

const ETS: &str = "\
[EnhancedTransmissionSelection]
Parent=root
Handle=3a
Bands=10
StrictBands=3
QuantumBytes=2 4 6
QuantumBytes=
QuantumBytes=1001 1002 1003
QuantumBytes=1004 1005
PriorityMap=8 7 6 5
PriorityMap=
PriorityMap=3 4 5
PriorityMap=6 7
";

const FQ: &str = "\
[FairQueueing]
Parent=root
Handle=0032
PacketLimit=1000
FlowLimit=200
QuantumBytes=1500
InitialQuantumBytes=13000
MaximumRate=1M
Buckets=512
OrphanMask=511
Pacing=yes
CEThresholdSec=100ms
";

const FQ_CODEL: &str = "\
[FairQueueingControlledDelay]
Parent=root
Handle=0034
PacketLimit=20480
MemoryLimitBytes=64M
Flows=2048
TargetSec=10ms
IntervalSec=200ms
QuantumBytes=1400
ECN=yes
CEThresholdSec=100ms
";

const FQ_PIE: &str = "\
[FlowQueuePIE]
Parent=root
Handle=3a
PacketLimit=200000
";

const GRED: &str = "\
[GenericRandomEarlyDetection]
Parent=root
Handle=0038
VirtualQueues=12
DefaultVirtualQueue=10
GenericRIO=yes
";

const HHF: &str = "\
[HeavyHitterFilter]
Parent=root
Handle=3a
PacketLimit=1022
";

const HTB_FIFO: &str = "\
[HierarchyTokenBucket]
Parent=root
Handle=0002
DefaultClass=30
RateToQuantum=20

[HierarchyTokenBucketClass]
Parent=root
ClassId=0002:0037
Priority=1
Rate=1M
CeilRate=0.5M
QuantumBytes=4000
MTUBytes=1700
OverheadBytes=100
BufferBytes=123456
CeilBufferBytes=123457

[PFIFO]
Parent=2:37
Handle=0037
PacketLimit=100000

[HierarchyTokenBucketClass]
Parent=root
ClassId=0002:003a
Priority=1
Rate=1M
CeilRate=0.5M

[BFIFO]
Parent=2:3a
Handle=003a
LimitBytes=1000000

[HierarchyTokenBucketClass]
Parent=root
ClassId=0002:003b
Priority=1
Rate=1M
CeilRate=0.5M

[PFIFOHeadDrop]
Parent=2:3b
Handle=003b
PacketLimit=1023

[HierarchyTokenBucketClass]
Parent=root
ClassId=0002:003c
Priority=1
Rate=1M
CeilRate=0.5M

[PFIFOFast]
Parent=2:3c
Handle=003c
";

const MQ: &str = "[ClassfulMultiQueueing]\nParent=root\nHandle=0002\n";

const MULTIQ: &str = "[BandMultiQueueing]\nParent=root\nHandle=0002\n";

const NETEM: &str = "\
[NetworkEmulator]
Parent=root
Handle=0030
DelaySec=50ms
DelayJitterSec=10ms
LossRate=20%
PacketLimit=100
";

const NETEM_COMPAT: &str = "\
[TrafficControlQueueingDiscipline]
Parent=root
NetworkEmulatorDelaySec=50ms
NetworkEmulatorDelayJitterSec=10ms
NetworkEmulatorLossRate=20%
NetworkEmulatorPacketLimit=100
";

const PIE: &str = "[PIE]\nParent=root\nHandle=3a\nPacketLimit=200000\n";

const QFQ: &str = "\
[QuickFairQueueing]
Parent=root
Handle=0002

[QuickFairQueueingClass]
Parent=root
ClassId=0002:0030
Weight=2
MaxPacketBytes=16000

[QuickFairQueueingClass]
Parent=root
ClassId=0002:0031
Weight=10
MaxPacketBytes=8000
";

const SFB: &str = "[StochasticFairBlue]\nParent=root\nHandle=0039\nPacketLimit=200000\n";

const SFQ: &str = "[StochasticFairnessQueueing]\nParent=root\nHandle=0036\nPerturbPeriodSec=5sec\n";

const TBF: &str = "\
[TokenBucketFilter]
Parent=root
Handle=0035
Rate=1G
BurstBytes=5000
LatencySec=70msec
PeakRate=100G
MTUBytes=1000000

[PFIFO]
Parent=35:0
Handle=0037
PacketLimit=100000
";

const TEQL: &str = "[TrivialLinkEqualizer]\nParent=root\nHandle=0031\nId=1\n";

#[test]
fn handles() {
    assert_eq!(parse_handle("2:30"), Ok(0x0002_0030));
    assert_eq!(parse_handle("ffff:0"), Ok(0xffff_0000));
    assert_eq!(parse_handle("0002:003c"), Ok(0x0002_003c));
    for invalid in [
        "", "2", ":", "2:", ":1", "2:1:1", "x:1", "10000:1", "1:10000",
    ] {
        assert!(parse_handle(invalid).is_err(), "{invalid}");
    }
}

#[test]
fn percent_and_ticks() {
    assert_eq!(parse_tc_percent("100%"), Ok(u32::MAX));
    assert_eq!(parse_tc_percent("0%"), Ok(0));
    assert_eq!(parse_tc_percent("20%"), Ok(858_993_459));
    assert!(parse_tc_percent("101%").is_err());

    // The kernel's tick has been 64 ns ever since it uses its high resolution clock for this.
    assert_eq!(tc_time_to_tick(50_000), Ok(781_250));
    assert_eq!(tc_time_to_tick(USEC_INFINITY), Err(Errno::ERANGE));
}

/// The attributes in TCA_OPTIONS.
type Options = Vec<(u16, Vec<u8>)>;

fn options(fill: impl FnOnce(&mut Message) -> Result) -> Vec<u8> {
    let nl = Netlink::open().unwrap();
    let mut message = Message::new_traffic_control(&nl, RTM_NEWQDISC, 1, 0, TC_H_ROOT).unwrap();
    fill(&mut message).unwrap();
    message.rewind(&nl).unwrap();
    message.read_data(TCA_OPTIONS).unwrap_or_default().to_vec()
}

/// What is sent for the disciplines and classes of the file, in this order, as bytes and as attributes.
fn messages(text: &str) -> (Vec<Vec<u8>>, Vec<Options>) {
    let m = manager_new(true).unwrap();
    let network = network(&m, text);
    let link = crate::networkd_link::link_alloc(1, 1, "test1", None, String::new());
    let qdiscs = network.qdiscs_by_section.values().map(|q| {
        let kind = q.kind.clone().unwrap();
        options(|message| kind.vtable().fill_message(&link, message))
    });
    let tclasses = network.tclasses_by_section.values().map(|t| {
        let kind = t.kind.clone().unwrap();
        options(|message| kind.vtable().fill_message(&link, message))
    });
    let raw: Vec<Vec<u8>> = qdiscs.chain(tclasses).collect();
    let attributes = raw
        .iter()
        .map(|o| rtattr_iter(o).map(|(t, data)| (t, data.to_vec())).collect())
        .collect();
    (raw, attributes)
}

fn u32s(fields: &[u32]) -> Vec<u8> {
    tc_util::u32s_to_bytes(fields)
}

/// Attributes that are numbers of 32 bits.
fn numbers(attributes: &[(u16, u32)]) -> Options {
    attributes
        .iter()
        .map(|(t, v)| (*t, v.to_ne_bytes().to_vec()))
        .collect()
}

#[test]
fn attributes_of_disciplines() {
    let mut cake = numbers(&[
        (TCA_CAKE_AUTORATE, 1),
        (TCA_CAKE_OVERHEAD, 128),
        (TCA_CAKE_MPU, 20),
        (TCA_CAKE_ATM, 1),
        (TCA_CAKE_RAW, 0),
        (TCA_CAKE_FLOW_MODE, 6),
        (TCA_CAKE_NAT, 1),
        (TCA_CAKE_DIFFSERV_MODE, 2),
        (TCA_CAKE_FWMARK, 0xff00),
        (TCA_CAKE_WASH, 1),
        (TCA_CAKE_SPLIT_GSO, 1),
        (TCA_CAKE_RTT, 1_000_000),
        (TCA_CAKE_ACK_FILTER, 2),
    ]);
    cake.insert(
        0,
        (TCA_CAKE_BASE_RATE64, 62_500_000u64.to_ne_bytes().to_vec()),
    );
    assert_eq!(messages(CAKE).1, [cake]);

    assert_eq!(
        messages(CODEL).1,
        [numbers(&[
            (TCA_CODEL_LIMIT, 2000),
            (TCA_CODEL_INTERVAL, 50_000),
            (TCA_CODEL_TARGET, 10_000),
            (TCA_CODEL_ECN, 1),
            (TCA_CODEL_CE_THRESHOLD, 100_000),
        ])]
    );
    assert_eq!(
        messages(FQ).1,
        [numbers(&[
            (TCA_FQ_PLIMIT, 1000),
            (TCA_FQ_FLOW_PLIMIT, 200),
            (TCA_FQ_QUANTUM, 1500),
            (TCA_FQ_INITIAL_QUANTUM, 13000),
            (TCA_FQ_RATE_ENABLE, 0),
            (TCA_FQ_FLOW_MAX_RATE, 125_000),
            (TCA_FQ_BUCKETS_LOG, 9),
            (TCA_FQ_ORPHAN_MASK, 511),
            (TCA_FQ_CE_THRESHOLD, 100_000),
        ])]
    );
    assert_eq!(
        messages(FQ_CODEL).1,
        [numbers(&[
            (TCA_FQ_CODEL_LIMIT, 20480),
            (TCA_FQ_CODEL_FLOWS, 2048),
            (TCA_FQ_CODEL_QUANTUM, 1400),
            (TCA_FQ_CODEL_INTERVAL, 200_000),
            (TCA_FQ_CODEL_TARGET, 10_000),
            (TCA_FQ_CODEL_ECN, 1),
            (TCA_FQ_CODEL_CE_THRESHOLD, 100_000),
            (TCA_FQ_CODEL_MEMORY_LIMIT, 64 << 20),
        ])]
    );
    assert_eq!(
        messages(FQ_PIE).1,
        [numbers(&[(TCA_FQ_PIE_LIMIT, 200_000)])]
    );
    assert_eq!(messages(HHF).1, [numbers(&[(TCA_HHF_BACKLOG_LIMIT, 1022)])]);
    assert_eq!(messages(PIE).1, [numbers(&[(TCA_PIE_LIMIT, 200_000)])]);
    assert_eq!(
        messages(QFQ).1[1..],
        [
            numbers(&[(TCA_QFQ_WEIGHT, 2), (TCA_QFQ_LMAX, 16000)]),
            numbers(&[(TCA_QFQ_WEIGHT, 10), (TCA_QFQ_LMAX, 8000)])
        ]
    );
}

#[test]
fn structures_of_disciplines() {
    assert_eq!(
        messages(GRED).1,
        [vec![(
            TCA_GRED_DPS,
            vec![12, 0, 0, 0, 10, 0, 0, 0, 1, 0, 0, 0]
        )]]
    );
    assert_eq!(
        messages(SFB).1,
        [vec![(
            TCA_SFB_PARMS,
            u32s(&[600_000, 60_000, 25, 20, 33, 3, 200_000, 10, 20])
        )]]
    );
    assert_eq!(messages(MULTIQ).0, [[0; 4]]);
    assert_eq!(
        messages(NETEM).0,
        [u32s(&[781_250, 100, 858_993_459, 0, 0, 156_250])]
    );
    assert_eq!(messages(NETEM_COMPAT).0, messages(NETEM).0);

    let mut sfq = vec![0; 72];
    sfq[4] = 5;
    assert_eq!(messages(SFQ).0, [sfq]);

    let quanta =
        [1001, 1002, 1003, 1004, 1005].map(|q| [8, u32::from(TCA_ETS_QUANTA_BAND) << 16 | 8, q]);
    let bands = [3, 4, 5, 6, 7].map(|b| [u32::from(TCA_ETS_PRIOMAP_BAND) << 16 | 5, b]);
    if cfg!(target_endian = "little") {
        const NESTED: u16 = 1 << 15;
        let quanta: Vec<u32> = quanta.iter().flat_map(|q| [q[1], q[2]]).collect();
        assert_eq!(
            messages(ETS).1,
            [vec![
                (TCA_ETS_NBANDS, vec![10]),
                (TCA_ETS_NSTRICT, vec![3]),
                (TCA_ETS_QUANTA | NESTED, u32s(&quanta)),
                (TCA_ETS_PRIOMAP | NESTED, u32s(bands.as_flattened())),
            ]]
        );
    }
}

#[test]
fn rate_tables() {
    let (_, tbf) = messages(TBF);
    let types: Vec<u16> = tbf[0].iter().map(|a| a.0).collect();
    assert_eq!(
        types,
        [
            TCA_TBF_PARMS,
            TCA_TBF_BURST,
            TCA_TBF_RTAB,
            TCA_TBF_PRATE64,
            TCA_TBF_PBURST,
            TCA_TBF_PTAB
        ]
    );
    let parms = &tbf[0][0].1;
    // cell_log, linklayer, overhead, cell_align, mpu, rate, and all of that again for the peak rate.
    assert_eq!(
        parms[..12],
        [vec![12, 1, 0, 0, 255, 255, 0, 0], u32s(&[125_000_000])].concat()
    );
    assert_eq!(
        parms[12..24],
        [vec![12, 1, 0, 0, 255, 255, 0, 0], u32s(&[u32::MAX])].concat()
    );
    // 70 ms with 1 Gbit/s and the burst. Then 40 µs for the burst, and 232 µs for the MTU, in ticks.
    assert_eq!(parms[24..], u32s(&[8_755_000, 625, 3625]));
    assert_eq!(tbf[0][3].1, 12_500_000_000u64.to_ne_bytes());
    // 4096 bytes take 32 µs.
    assert_eq!(tbf[0][2].1[..4], 500u32.to_ne_bytes());
    assert_eq!(tbf[0][2].1.len(), 1024);

    let (_, htb) = messages(HTB_FIFO);
    assert_eq!(htb[0], [(TCA_HTB_INIT, u32s(&[3, 20, 0x30, 0, 0]))]);
    let class = &htb[5];
    assert_eq!(
        class.iter().map(|a| a.0).collect::<Vec<_>>(),
        [TCA_HTB_PARMS, TCA_HTB_RTAB, TCA_HTB_CTAB]
    );
    let parms = &class[0].1;
    assert_eq!(
        parms[..12],
        [vec![3, 1, 100, 0, 255, 255, 0, 0], u32s(&[125_000])].concat()
    );
    assert_eq!(
        parms[12..24],
        [vec![3, 1, 100, 0, 255, 255, 0, 0], u32s(&[62_500])].concat()
    );
    // 987648 and 1975312 µs, in ticks. Then the quantum, the level and the priority.
    assert_eq!(parms[24..], u32s(&[15_432_000, 30_864_250, 4000, 0, 1]));
}

/// Settings that are far out of what makes sense must not do any harm.
#[test]
fn extreme_values() {
    let m = manager_new(true).unwrap();
    let link = crate::networkd_link::link_alloc(1, 1, "test1", None, String::new());
    let nl = Netlink::open().unwrap();
    for text in [
        "[TokenBucketFilter]\nRate=15E\nPeakRate=15E\nLatencySec=infinity\nBurstBytes=4294967295\nMTUBytes=4294967295\nMPUBytes=15E\n",
        "[TokenBucketFilter]\nRate=8\nLimitBytes=15E\nBurstBytes=1\n",
        "[HierarchyTokenBucketClass]\nRate=8\nMTUBytes=4294967295\nBufferBytes=4294967295\nOverheadBytes=65535\n",
        "[HierarchyTokenBucketClass]\nRate=15E\nCeilRate=15E\n",
        "[NetworkEmulator]\nDelaySec=1000y\n",
        "[NetworkEmulator]\nDelaySec=\nDelayJitterSec=\nLossRate=100%\nDuplicateRate=100%\n",
        "[StochasticFairnessQueueing]\nPerturbPeriodSec=infinity\n",
        "[ControlledDelay]\nTargetSec=infinity\nIntervalSec=infinity\nCEThresholdSec=infinity\n",
    ] {
        let network = network(&m, text);
        assert_eq!(
            network.qdiscs_by_section.len() + network.tclasses_by_section.len(),
            1,
            "{text}"
        );
        let mut message = Message::new_traffic_control(&nl, RTM_NEWQDISC, 1, 0, TC_H_ROOT).unwrap();
        for qdisc in network.qdiscs_by_section.values() {
            let _ = qdisc
                .kind
                .as_ref()
                .unwrap()
                .vtable()
                .fill_message(&link, &mut message);
        }
        for tclass in network.tclasses_by_section.values() {
            let _ = tclass
                .kind
                .as_ref()
                .unwrap()
                .vtable()
                .fill_message(&link, &mut message);
        }
    }
}

#[test]
fn parents_and_handles() {
    let m = manager_new(true).unwrap();
    let qdisc = |text: &str| {
        network(&m, text)
            .qdiscs_by_section
            .values()
            .next()
            .map(|q| (q.parent, q.handle))
    };

    assert_eq!(qdisc("[PIE]\nPacketLimit=1\n"), Some((TC_H_ROOT, 0)));
    assert_eq!(
        qdisc("[PIE]\nParent=1:2\nHandle=ffff\n"),
        Some((0x0001_0002, 0xffff_0000))
    );
    assert_eq!(qdisc("[PIE]\nHandle=3a\nHandle=\n"), Some((TC_H_ROOT, 0)));
    assert_eq!(
        qdisc("[QDisc]\nParent=ingress\n"),
        Some((TC_H_CLSACT, 0xffff_0000))
    );
    assert_eq!(
        qdisc("[QDisc]\nParent=clsact\nHandle=5\n"),
        Some((TC_H_CLSACT, 0x0005_0000))
    );
    assert_eq!(qdisc("[PIE]\nParent=\n"), None);
    assert_eq!(qdisc("[PIE]\nParent=1\n"), None);
    assert_eq!(qdisc("[PIE]\nHandle=10000\n"), None);
    // The kind of the discipline becomes known with the second setting, which begins with a new object.
    let compat =
        "[TrafficControlQueueingDiscipline]\nParent=nonsense\nNetworkEmulatorPacketLimit=5\n";
    assert_eq!(qdisc(compat), Some((TC_H_ROOT, 0)));

    let two = network(
        &m,
        "[PIE]\nParent=root\nHandle=1\n[HeavyHitterFilter]\nParent=root\nHandle=2\n[PFIFO]\nParent=1:0\n",
    );
    let handles: Vec<u32> = two
        .qdiscs_by_section
        .values()
        .map(|q| q.handle >> 16)
        .collect();
    assert_eq!(handles, [1, 0]);

    let kinds = network(&m, &[QDISC_CLSACT, TEQL].concat());
    let kinds: Vec<_> = kinds
        .qdiscs_by_section
        .values()
        .map(|q| q.get_tca_kind().unwrap().into_owned())
        .collect();
    assert_eq!(kinds, ["clsact", "teql1"]);
}

const QDISC_CLSACT: &str = "[QDisc]\nParent=clsact\n";

#[test]
fn invalid_sections_are_dropped() {
    let m = manager_new(true).unwrap();
    let count = |text: &str| {
        let n = network(&m, text);
        n.qdiscs_by_section.len() + n.tclasses_by_section.len()
    };

    assert_eq!(count(NETEM_COMPAT), 1);
    for valid in [
        CAKE, CODEL, ETS, FQ, FQ_CODEL, FQ_PIE, GRED, HHF, MQ, MULTIQ, NETEM, PIE, SFB, SFQ, TEQL,
    ] {
        assert_eq!(count(valid), 1, "{valid}");
        assert_eq!(count(&format!("{valid}Handle=x\n")), 0, "{valid}");
    }
    assert_eq!(count(HTB_FIFO), 9);

    for invalid in [
        "[CAKE]\nOverheadBytes=257\n",
        "[CAKE]\nOverheadBytes=-65\n",
        "[CAKE]\nMPUBytes=0\n",
        "[CAKE]\nCompensationMode=x\n",
        "[CAKE]\nFirewallMark=0\n",
        "[CAKE]\nRTTSec=0\n",
        "[CAKE]\nRTTSec=infinity\n",
        "[ControlledDelay]\nECN=x\n",
        "[EnhancedTransmissionSelection]\nBands=17\n",
        "[EnhancedTransmissionSelection]\nParent=root\n",
        "[EnhancedTransmissionSelection]\nBands=2\nStrictBands=1\nQuantumBytes=1 2\n",
        "[EnhancedTransmissionSelection]\nBands=2\nPriorityMap=0 1 2\n",
        "[FairQueueing]\nQuantumBytes=4G\n",
        "[FairQueueingControlledDelay]\nMemoryLimitBytes=4294967295\n",
        "[FlowQueuePIE]\nPacketLimit=0\n",
        "[GenericRandomEarlyDetection]\nVirtualQueues=1\nDefaultVirtualQueue=1\n",
        "[BFIFO]\nLimitBytes=4G\n",
        "[TokenBucketFilter]\nRate=1M\nBurstBytes=5000\n",
        "[TokenBucketFilter]\nRate=1M\nBurstBytes=5000\nLatencySec=1\nLimitBytes=1\n",
        "[TokenBucketFilter]\nLatencySec=1\nBurstBytes=5000\n",
        "[TokenBucketFilter]\nRate=1M\nLatencySec=1\n",
        "[TokenBucketFilter]\nRate=1M\nLatencySec=1\nBurstBytes=5000\nPeakRate=2M\n",
        "[DeficitRoundRobinSchedulerClass]\nQuantumBytes=x\n",
        "[HierarchyTokenBucketClass]\nCeilRate=1M\n",
        "[HierarchyTokenBucketClass]\nRate=1M\nOverheadBytes=64K\n",
        "[QuickFairQueueingClass]\nWeight=1025\n",
        "[QuickFairQueueingClass]\nWeight=0\n",
        "[QuickFairQueueingClass]\nMaxPacketBytes=511\n",
        "[QuickFairQueueingClass]\nMaxPacketBytes=65537\n",
        "[QuickFairQueueingClass]\nClassId=2\n",
    ] {
        assert_eq!(count(invalid), 0, "{invalid}");
    }

    // An empty value is the default, and words of a list that cannot be used are skipped.
    assert_eq!(
        messages("[CAKE]\nOverheadBytes=5\nOverheadBytes=\nNAT=yes\nNAT=\nRTTSec=1\nRTTSec=\n").1,
        [vec![]]
    );
    let too_many = format!(
        "[EnhancedTransmissionSelection]\nQuantumBytes=0 x 4G {}\n",
        "7 ".repeat(20)
    );
    assert_eq!(messages(&too_many).1[0][1].1.len(), 16 * 8);
}

/// Applies the configuration to the link, and waits until all of it is done.
fn configure(m: &mut Manager, name: &str, text: &str) -> Rc<Link> {
    let link = link(m, name, Rc::new(network(m, text)));
    link_request_traffic_control(m, &link).unwrap();
    wait_until(m, || {
        link.tc_configured.get() || link.state.get() != LinkState::Configuring
    });
    assert!(link.tc_configured.get(), "{text}");
    settle(m);
    link
}

#[test]
#[ignore = "changes the kernel, needs root in a virtual machine"]
fn kernel_has_what_is_configured() {
    let Some(ns) = Namespace::enter() else { return };
    let cases: &[(&str, &[&str], &[&str])] = &[
        (
            CAKE,
            &[
                "qdisc cake 3a: root",
                "bandwidth 500Mbit",
                "autorate-ingress",
                "diffserv8",
                "dual-dsthost",
                " nat",
                " wash",
                " split-gso",
                " raw",
                " atm",
                "overhead 128",
                "mpu 20",
                "fwmark 0xff00",
                "rtt 1s",
                "ack-filter-aggressive",
            ],
            &[],
        ),
        (
            CODEL,
            &[
                "qdisc codel 33: root",
                "limit 2000p target 10ms ce_threshold 100ms interval 50ms ecn",
            ],
            &[],
        ),
        (
            DRR,
            &["qdisc drr 2: root"],
            &["class drr 2:30 root quantum 2000b"],
        ),
        (
            ETS,
            &[
                "qdisc ets 3a: root",
                "bands 10 strict 3",
                "quanta 1001 1002 1003 1004 1005",
                "priomap 3 4 5 6 7",
            ],
            &[],
        ),
        (
            FQ,
            &[
                "qdisc fq 32: root",
                "limit 1000p flow_limit 200p buckets 512 orphan_mask 511",
                "quantum 1500",
                "initial_quantum 13000",
                "maxrate 1Mbit",
                "nopacing",
            ],
            &[],
        ),
        (
            FQ_CODEL,
            &[
                "qdisc fq_codel 34: root",
                "limit 20480p flows 2048 quantum 1400 target 10ms ce_threshold 100ms interval 200ms memory_limit 64Mb ecn",
            ],
            &[],
        ),
        (FQ_PIE, &["qdisc fq_pie 3a: root", "limit 200000p"], &[]),
        (
            GRED,
            &["qdisc gred 38: root", "vqs 12 default 10 grio"],
            &[],
        ),
        (HHF, &["qdisc hhf 3a: root", "limit 1022p"], &[]),
        (
            HTB_FIFO,
            &[
                "qdisc htb 2: root",
                "default 0x30",
                "qdisc pfifo 37: parent 2:37",
                "limit 100000p",
                "qdisc bfifo 3a: parent 2:3a",
                "limit 1000000b",
                "qdisc pfifo_head_drop 3b: parent 2:3b",
                "limit 1023p",
                "qdisc pfifo_fast 3c: parent 2:3c",
            ],
            &[
                "class htb 2:37 root leaf 37: ",
                "class htb 2:3a root leaf 3a: ",
                "class htb 2:3b root leaf 3b: ",
                "class htb 2:3c root leaf 3c: ",
                "prio 1 quantum 4000 rate 1Mbit overhead 100 ceil 500Kbit",
                "burst 123456b",
                "cburst 123457b",
            ],
        ),
        (QDISC_CLSACT, &["qdisc clsact ffff: parent ffff:fff1"], &[]),
        (
            "[QDisc]\nParent=ingress\n",
            &["qdisc ingress ffff: parent ffff:fff1"],
            &[],
        ),
        (MQ, &["qdisc mq 2: root"], &[]),
        (MULTIQ, &["qdisc multiq 2: root"], &[]),
        (
            NETEM,
            &[
                "qdisc netem 30: root",
                "limit 100 delay 50ms  10ms loss 20%",
            ],
            &[],
        ),
        (
            NETEM_COMPAT,
            &[
                "qdisc netem ",
                ": root",
                "limit 100 delay 50ms  10ms loss 20%",
            ],
            &[],
        ),
        (PIE, &["qdisc pie 3a: root", "limit 200000"], &[]),
        (
            QFQ,
            &["qdisc qfq 2: root"],
            &[
                "class qfq 2:30 root weight 2 maxpkt 16000",
                "class qfq 2:31 root weight 10 maxpkt 8000",
            ],
        ),
        (SFB, &["qdisc sfb 39: root", "limit 200000"], &[]),
        (SFQ, &["qdisc sfq 36: root", "perturb 5sec"], &[]),
        (
            TBF,
            &[
                "qdisc tbf 35: root",
                "rate 1Gbit burst 5000b peakrate 100Gbit minburst 999200b lat 70ms",
            ],
            &[],
        ),
    ];

    for (text, qdiscs, tclasses) in cases {
        ns.run("ip link add dummy98 numtxqueues 4 type dummy");
        ns.run("ip link set dummy98 up");
        let mut m = ns.manager();
        let link = configure(&mut m, "dummy98", text);

        let output = ns.run("tc qdisc show dev dummy98");
        for expected in *qdiscs {
            assert!(output.contains(expected), "{expected}");
        }
        let output = ns.run("tc -d class show dev dummy98");
        for expected in *tclasses {
            assert!(output.contains(expected), "{expected}");
        }

        // We know of them by the notifications.
        let network = link.network().unwrap();
        for qdisc in network.qdiscs_by_section.values().filter(|q| q.handle != 0) {
            let known =
                qdisc::link_find_qdisc(&link, qdisc.handle, qdisc.get_tca_kind().as_deref())
                    .unwrap();
            assert_eq!(known.source.get(), NetworkConfigSource::Static);
            assert_eq!(known.state.get(), NetworkConfigState::CONFIGURED);
        }
        for tclass in network.tclasses_by_section.values() {
            let known = tclass::link_find_tclass(&link, tclass.classid).unwrap();
            assert_eq!(known.state.get(), NetworkConfigState::CONFIGURED);
        }
        ns.run("ip link delete dummy98");
    }

    // The same discipline once more with another parameter, https://github.com/systemd/systemd/issues/31226
    ns.run("ip link add dummy98 type dummy");
    let mut m = ns.manager();
    configure(&mut m, "dummy98", CAKE);
    configure(&mut m, "dummy98", &format!("{CAKE}Bandwidth=250M\n"));
    assert!(
        ns.run("tc qdisc show dev dummy98")
            .contains("bandwidth 250Mbit")
    );
}

/// https://github.com/systemd/systemd/issues/32247 and 32254
#[test]
#[ignore = "changes the kernel, needs root in a virtual machine"]
fn changes_by_others() {
    let Some(ns) = Namespace::enter() else { return };
    ns.run("ip link add dummy98 type dummy");
    ns.run("ip link set dummy98 up");
    let mut m = ns.manager();
    let link = crate::networkd_link::link_get_by_name(&m, "dummy98").unwrap();
    for _ in 0..5 {
        ns.run("tc qdisc replace dev dummy98 root fq");
        ns.run("tc qdisc replace dev dummy98 root fq pacing");
        ns.run("tc qdisc replace dev dummy98 handle 10: root tbf rate 0.5mbit burst 5kb latency 70ms peakrate 1mbit minburst 1540");
        ns.run("tc qdisc add dev dummy98 parent 10:1 handle 100: sfq");
        settle(&mut m);

        let kinds = || {
            let mut kinds: Vec<_> = link
                .qdiscs()
                .iter()
                .map(|q| q.get_tca_kind().unwrap().into_owned())
                .collect();
            kinds.sort();
            kinds
        };
        assert_eq!(kinds(), ["sfq", "tbf"]);
        // The kernel does not tell about this one, it has to be asked.
        assert!(tclass::link_find_tclass(&link, 0x0010_0001).is_some());

        ns.run("tc qdisc delete dev dummy98 root");
        settle(&mut m);
        assert_eq!(kinds(), Vec::<String>::new());
        assert!(link.tclasses().is_empty());
    }
}

/// The kernel's refusal is a failure of the link.
#[test]
#[ignore = "changes the kernel, needs root in a virtual machine"]
fn refused_by_the_kernel() {
    let Some(ns) = Namespace::enter() else { return };
    ns.run("ip link add dummy98 type dummy");
    let mut m = ns.manager();
    let network = Rc::new(network(
        &m,
        "[GenericRandomEarlyDetection]\nVirtualQueues=17\nDefaultVirtualQueue=1\n",
    ));
    let link = link(&m, "dummy98", network);
    link_request_traffic_control(&mut m, &link).unwrap();
    // After it failed the link is initialized once more.
    wait_until(&mut m, || link.state.get() != LinkState::Configuring);
    assert!(!link.tc_configured.get());
    assert!(!ns.run("tc qdisc show dev dummy98").contains("gred"));
}
