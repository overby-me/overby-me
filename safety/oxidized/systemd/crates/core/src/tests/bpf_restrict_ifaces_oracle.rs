//! Upstream's programs and ours decide about the same interfaces, each for a cgroup of its own. The kernel runs them
//! for a packet of any interface, and packets go over some of them, through sockets that are open while the lists
//! change.

use bpf_oracle::{Loaded, Object, Random, rounds};
use nix::sched::{CloneFlags, setns, unshare};
use sd_basic::log::{LOG_EMERG, log_set_max_level};
use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::io::ErrorKind;
use std::net::UdpSocket;
use std::os::fd::AsRawFd;
use std::process::Command;
use std::time::Duration;

use super::*;
use crate::bpf_test_util::TestCgroup;

/// Those without packets
const DUMMIES: usize = 60;
const LINKS: usize = 4;
const PROGRAMS: [&str; 2] = ["sd_restrictif_e", "sd_restrictif_i"];

fn upstream(is_allow_list: bool, n_interfaces: usize) -> Loaded {
    let object = Object::open("libsystemd-core-262.so", &PROGRAMS);
    object.set_max_entries("sd_restrictif", n_interfaces.max(1));
    object.set_initial_value(".rodata", &[is_allow_list.into()]);
    object.load()
}

/// `BPF_PROG_TEST_RUN`: what the program says about a packet of that interface
fn decision(program: BorrowedFd<'_>, ifindex: u32) -> u32 {
    /// The part of `union bpf_attr`
    #[repr(C)]
    #[derive(Default)]
    struct TestRun {
        prog_fd: u32,
        retval: u32,
        data_size_in: u32,
        data_size_out: u32,
        data_in: u64,
        data_out: u64,
        repeat: u32,
        duration: u32,
        ctx_size_in: u32,
        ctx_size_out: u32,
        ctx_in: u64,
        ctx_out: u64,
    }
    const BPF_PROG_TEST_RUN: i32 = 10;
    /// `struct __sk_buff`
    const CONTEXT_SIZE: usize = 192;

    let mut packet = [0u8; 64];
    // ETH_P_IP
    packet[12] = 8;
    let mut context = [0u32; CONTEXT_SIZE / 4];
    context[SKB_IFINDEX as usize / 4] = ifindex;
    let mut attr = TestRun {
        prog_fd: program.as_raw_fd() as u32,
        data_size_in: packet.len() as u32,
        data_in: ptr(&packet),
        ctx_size_in: CONTEXT_SIZE as u32,
        ctx_in: ptr(&context),
        ..Default::default()
    };
    // SAFETY: the structure for this command. The kernel only reads what it refers to, and that is still there.
    let result = unsafe { bpf(BPF_PROG_TEST_RUN, &mut attr) };
    result.unwrap_or_else(|e| panic!("interface {ifindex}: {e}"));
    attr.retval
}

fn ip(arguments: &str) {
    let status = Command::new("ip")
        .args(arguments.split(' '))
        .status()
        .unwrap();
    assert!(status.success(), "ip {arguments}");
}

/// A socket of a cgroup, and the one at the other end of the link
struct Connection {
    near: UdpSocket,
    far: UdpSocket,
}

fn arrives(from: &UdpSocket, to: &UdpSocket, number: u32) -> bool {
    match from.send(&number.to_ne_bytes()) {
        Ok(_) => {}
        // A program does not let it out.
        Err(e) if e.kind() == ErrorKind::PermissionDenied => return false,
        Err(e) => panic!("{e}"),
    }
    let mut b = [0; 4];
    match to.recv(&mut b) {
        Ok(4) => {
            assert_eq!(u32::from_ne_bytes(b), number);
            true
        }
        Err(e) if e.kind() == ErrorKind::WouldBlock => false,
        r => panic!("{r:?}"),
    }
}

#[test]
#[ignore = "needs root, a kernel of its own, $PRISTINE and $LIBBPF"]
fn decides_as_upstream() {
    log_set_max_level(LOG_EMERG);
    let cgroups = TestCgroup::pair("restrict-ifaces");
    // Of this thread
    let namespace = || std::fs::File::open("/proc/thread-self/ns/net").unwrap();
    let before = namespace();
    unshare(CloneFlags::CLONE_NEWNET).unwrap();
    let far = namespace();
    unshare(CloneFlags::CLONE_NEWNET).unwrap();
    let near = namespace();
    let far_path = format!("/proc/{}/fd/{}", std::process::id(), far.as_raw_fd());
    ip("link set lo up");
    for i in 0..DUMMIES {
        ip(&format!("link add dummy{i} type dummy"));
    }
    for i in 0..LINKS {
        ip(&format!(
            "link add near{i} type veth peer name far{i} netns {far_path}"
        ));
        ip(&format!("address add 10.0.{i}.1/24 dev near{i}"));
        ip(&format!("link set near{i} up"));
    }
    setns(&far, CloneFlags::CLONE_NEWNET).unwrap();
    for i in 0..LINKS {
        ip(&format!("address add 10.0.{i}.2/24 dev far{i}"));
        ip(&format!("link set far{i} up"));
    }
    let bind = |address: &str| {
        let s = UdpSocket::bind(address).unwrap();
        // The other end answers in microseconds.
        s.set_read_timeout(Some(Duration::from_millis(5))).unwrap();
        s
    };
    let connections: Vec<Vec<Connection>> = cgroups
        .iter()
        .map(|c| {
            let connect = |i| {
                c.leave();
                setns(&far, CloneFlags::CLONE_NEWNET).unwrap();
                let far = bind(&format!("10.0.{i}.2:0"));
                setns(&near, CloneFlags::CLONE_NEWNET).unwrap();
                c.join();
                let near = bind(&format!("10.0.{i}.1:0"));
                near.connect(far.local_addr().unwrap()).unwrap();
                far.connect(near.local_addr().unwrap()).unwrap();
                Connection { near, far }
            };
            (0..LINKS).map(connect).collect()
        })
        .collect();
    for c in connections.iter().flatten() {
        // The first packet has to find the other end.
        c.near
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        c.far
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        assert!(arrives(&c.near, &c.far, 0) && arrives(&c.far, &c.near, 0));
        c.near
            .set_read_timeout(Some(Duration::from_millis(5)))
            .unwrap();
        c.far
            .set_read_timeout(Some(Duration::from_millis(5)))
            .unwrap();
    }

    let names = nix::net::if_::if_nameindex().unwrap();
    let interfaces: Vec<(u32, String)> = names
        .iter()
        .map(|i| (i.index(), i.name().to_str().unwrap().to_owned()))
        .collect();
    assert_eq!(interfaces.len(), 1 + DUMMIES + LINKS);
    let links: Vec<u32> = (0..LINKS)
        .map(|i| {
            interfaces
                .iter()
                .find(|n| n.1 == format!("near{i}"))
                .unwrap()
                .0
        })
        .collect();

    let mut r = Random::default();
    let directories = cgroups.each_ref().map(TestCgroup::open);
    let (mut n, mut denied, mut packets, mut arrived) = (0, 0, 0, 0);
    let mut differences = String::new();
    let mut attached = Vec::new();
    for round in 0..rounds(300) {
        let is_allow_list = r.below(2) == 0;
        let list: BTreeSet<u32> = match r.below(6) {
            0 => BTreeSet::new(),
            1 => interfaces.iter().map(|i| i.0).collect(),
            _ => (0..r.below(20))
                .map(|_| {
                    if r.below(2) == 0 {
                        r.one_of(&links)
                    } else {
                        interfaces[r.below(interfaces.len())].0
                    }
                })
                .collect(),
        };
        let ours = load_programs(is_allow_list, list.len()).unwrap();
        let theirs = upstream(is_allow_list, list.len());
        for i in &list {
            bpf_map_update_element(ours.map.as_fd(), i, &0u8).unwrap();
            bpf_map_update_element(theirs.map_fd("sd_restrictif"), i, &0u8).unwrap();
        }
        // There is no place for one more, in either.
        let more = [ours.map.as_fd(), theirs.map_fd("sd_restrictif")]
            .map(|m| bpf_map_update_element(m, &(!0u32), &0u8));
        if !list.is_empty() {
            assert_eq!(more, [Err(Errno::E2BIG); 2]);
        }
        let programs = [
            [ours.egress.as_fd(), ours.ingress.as_fd()],
            PROGRAMS.map(|p| theirs.program_fd(p)),
        ];
        for (i, name) in &interfaces {
            let [ours, theirs] = programs.map(|p| p.map(|p| decision(p, *i)));
            n += 2;
            denied += theirs.iter().filter(|d| **d == 0).count();
            if ours != theirs {
                writeln!(differences, "round {round}: {name}: upstream {theirs:?}, ours {ours:?}, allow {is_allow_list}, {list:?}").unwrap();
            }
        }

        attached = programs
            .iter()
            .zip(&directories)
            .flat_map(|(p, d)| {
                p.iter()
                    .zip([BPF_CGROUP_INET_EGRESS, BPF_CGROUP_INET_INGRESS])
                    .map(|(p, t)| bpf_program_attach_cgroup(*p, d.as_fd(), t).unwrap())
            })
            .collect::<Vec<_>>();
        for (link, i) in links.iter().enumerate() {
            let [ours, theirs] = [0, 1].map(|c| {
                let c = &connections[c][link];
                [
                    arrives(&c.near, &c.far, round as u32),
                    arrives(&c.far, &c.near, round as u32),
                ]
            });
            packets += 2;
            arrived += theirs.iter().filter(|a| **a).count();
            assert_eq!(
                theirs[0],
                decision(programs[1][0], *i) != 0,
                "not what the program says"
            );
            if ours != theirs {
                writeln!(differences, "round {round}: packets over near{link}: upstream {theirs:?}, ours {ours:?}, allow {is_allow_list}, {list:?}").unwrap();
            }
        }
    }
    drop(attached);
    setns(&before, CloneFlags::CLONE_NEWNET).unwrap();
    println!(
        "restrict-ifaces: {n} decisions, {denied} of them no, {packets} packets, {arrived} arrived, {} differ",
        differences.lines().count()
    );
    assert_eq!(differences, "");
    assert!(denied > n / 10 && denied < n * 9 / 10);
}
