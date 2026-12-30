//! Upstream's programs and ours decide about the same sockets, each in a cgroup of its own. A socket belongs to the
//! cgroup that it was made in, whoever binds it, and the lists change after that.

use bpf_oracle::{Loaded, Object, Random, rounds};
use nix::sys::socket::{SockaddrIn, SockaddrIn6, SockaddrLike};
use sd_basic::log::{LOG_EMERG, log_set_max_level};
use std::fmt::Write as _;
use std::os::fd::{AsRawFd, FromRawFd};
use std::str::FromStr;

use super::*;
use crate::bpf_test_util::TestCgroup;

/// `prepare_socket_bind_bpf()` with upstream's programs
fn upstream(allow: &[CGroupSocketBindItem], deny: &[CGroupSocketBindItem]) -> Loaded {
    const MAPS: [&str; 2] = ["sd_bind_allow", "sd_bind_deny"];
    let object = Object::open("libsystemd-core-262.so", &["sd_bind4", "sd_bind6"]);
    for (map, items) in MAPS.into_iter().zip([allow, deny]) {
        object.set_max_entries(map, items.len().max(1));
    }
    let object = object.load();
    for (map, items) in MAPS.into_iter().zip([allow, deny]) {
        let rules = items.iter().map(|i| {
            [
                i.address_family as u32,
                i.ip_protocol as u32,
                u32::from(i.port_min) << 16 | u32::from(i.nr_ports),
            ]
        });
        let nothing = items.is_empty().then_some([u32::MAX, 0, 0]);
        for (i, rule) in (0u32..).zip(rules.chain(nothing)) {
            bpf_map_update_element(object.map_fd(map), &i, &rule).unwrap();
        }
    }
    object
}

const PORTS: [u16; 12] = [
    0, 1, 2, 3, 80, 1023, 1024, 6666, 32_767, 32_768, 65_534, 65_535,
];

fn port(r: &mut Random) -> u16 {
    if r.below(4) == 0 {
        r.below(65536) as u16
    } else {
        r.one_of(&PORTS)
    }
}

fn item(r: &mut Random) -> CGroupSocketBindItem {
    let port_min = port(r);
    CGroupSocketBindItem {
        address_family: r.one_of(&[libc::AF_UNSPEC, libc::AF_INET, libc::AF_INET6]),
        // The last one is nothing that the settings have.
        ip_protocol: r.one_of(&[
            0,
            libc::IPPROTO_TCP,
            libc::IPPROTO_UDP,
            libc::IPPROTO_TCP,
            libc::IPPROTO_UDP,
            libc::IPPROTO_MPTCP,
        ]),
        nr_ports: match r.below(5) {
            0 => 0,
            1 => 1,
            2 => 1 + r.below(4) as u16,
            // Up to the last port
            3 => 0_u16.wrapping_sub(port_min),
            _ => r.below(65536) as u16,
        },
        port_min,
    }
}

fn items(r: &mut Random) -> Vec<CGroupSocketBindItem> {
    let n = match r.below(8) {
        0..2 => 0,
        2..6 => 1 + r.below(4),
        6 => r.below(SOCKET_BIND_MAX_RULES),
        _ => SOCKET_BIND_MAX_RULES,
    };
    (0..n).map(|_| item(r)).collect()
}

#[derive(Clone, Copy, Debug)]
struct Case {
    family: i32,
    kind: i32,
    protocol: i32,
    address: &'static str,
    port: u16,
}

impl Case {
    fn new(r: &mut Random) -> Self {
        let (kind, protocol) = r.one_of(&[
            (libc::SOCK_STREAM, 0),
            (libc::SOCK_DGRAM, 0),
            (libc::SOCK_STREAM, libc::IPPROTO_MPTCP),
            (libc::SOCK_RAW, libc::IPPROTO_UDP),
        ]);
        let (family, address) = r.one_of(&[
            (libc::AF_INET, "0.0.0.0"),
            (libc::AF_INET, "127.0.0.1"),
            (libc::AF_INET, "192.0.2.1"),
            (libc::AF_INET6, "::"),
            (libc::AF_INET6, "::1"),
            (libc::AF_INET6, "::ffff:127.0.0.1"),
            // For a socket of the other family
            (libc::AF_INET6, "127.0.0.1"),
            (libc::AF_INET, "::1"),
        ]);
        Self {
            family,
            kind,
            protocol,
            address,
            port: port(r),
        }
    }

    fn socket(&self) -> OwnedFd {
        // SAFETY: only numbers, and the descriptor is new.
        unsafe {
            let fd = libc::socket(self.family, self.kind | libc::SOCK_CLOEXEC, self.protocol);
            assert!(fd >= 0, "{self:?}: {}", std::io::Error::last_os_error());
            OwnedFd::from_raw_fd(fd)
        }
    }

    fn bind(&self, socket: &OwnedFd) -> Result {
        let text = match self.address.contains(':') {
            true => format!("[{}]:{}", self.address, self.port),
            false => format!("{}:{}", self.address, self.port),
        };
        let address: Box<dyn SockaddrLike> = match SockaddrIn::from_str(&text) {
            Ok(a) => Box::new(a),
            Err(_) => Box::new(SockaddrIn6::from_str(&text).unwrap()),
        };
        // SAFETY: an address and its length.
        let r = unsafe { libc::bind(socket.as_raw_fd(), address.as_ptr(), address.len()) };
        Errno::result(r).map(drop)
    }
}

#[test]
#[ignore = "needs root, a kernel of its own, $PRISTINE and $LIBBPF"]
fn decides_as_upstream() {
    log_set_max_level(LOG_EMERG);
    let mut r = Random::default();
    let cgroups = TestCgroup::pair("socket-bind");
    let directories = cgroups.each_ref().map(TestCgroup::open);
    let (mut n, mut denied, mut other) = (0, 0, 0);
    let mut differences = String::new();
    let mut links = Vec::new();
    for round in 0..rounds(300) {
        let (allow, deny) = (items(&mut r), items(&mut r));
        let cases: Vec<_> = (0..64).map(|_| Case::new(&mut r)).collect();
        // Made while the last lists are in effect
        let sockets = cgroups.each_ref().map(|c| {
            c.join();
            cases.iter().map(Case::socket).collect::<Vec<_>>()
        });
        let ours = prepare_socket_bind_bpf(false, &allow, &deny).unwrap();
        let theirs = upstream(&allow, &deny);
        let programs = [
            [ours.bind4.as_fd(), ours.bind6.as_fd()],
            ["sd_bind4", "sd_bind6"].map(|p| theirs.program_fd(p)),
        ];
        let new: Vec<_> = programs
            .iter()
            .zip(&directories)
            .flat_map(|(p, d)| {
                p.iter()
                    .zip([BPF_CGROUP_INET4_BIND, BPF_CGROUP_INET6_BIND])
                    .map(move |(p, t)| bpf_program_attach_cgroup(*p, d.as_fd(), t).unwrap())
            })
            .collect();
        // Units have the new ones before the old ones are gone as well.
        links = new;
        let [ours, theirs] = sockets;
        for ((case, ours), theirs) in cases.iter().zip(ours).zip(theirs) {
            // One after the other, as only one can have a port.
            let theirs = case.bind(&{ theirs });
            let ours = case.bind(&{ ours });
            n += 1;
            denied += usize::from(theirs == Err(Errno::EPERM));
            other += usize::from(theirs.is_err_and(|e| e != Errno::EPERM));
            if ours != theirs {
                writeln!(differences, "round {round}: {case:?}: upstream {theirs:?}, ours {ours:?}, allow {allow:?}, deny {deny:?}").unwrap();
            }
        }
    }
    drop(links);
    println!(
        "socket-bind: {n} sockets, {denied} denied, {other} with other errors, {} differ",
        differences.lines().count()
    );
    assert_eq!(differences, "");
    assert!(denied > n / 10 && denied < n * 9 / 10);
}
