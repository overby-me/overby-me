//! Upstream's program and ours see the same writes to sysctls, and report the same. Both belong to one cgroup, that the
//! writes come from.

use std::fs::File;
use std::io::{Read, Write as _};
use std::os::fd::{AsFd, AsRawFd};
use std::os::unix::fs::FileExt;
use std::process::{Command, Stdio};

use bpf_oracle::{Object, Random, rounds};
use sd_basic::cgroup_util::{cg_attach, cg_create, cg_path_open, cg_pid_get_path, cg_trim};
use sd_bpf::bpf_link::bpf_program_attach_cgroup;
use sd_bpf::bpf_ringbuf::RingBuffer;

use super::*;

/// Below /proc/sys. Most can be written to, `IF` is an interface.
const PATHS: &[&str] = &[
    "net/ipv4/conf/IF/forwarding",
    "net/ipv4/conf/IF/rp_filter",
    "net/ipv4/conf/IF/igmpv3_unsolicited_report_interval",
    "net/ipv6/conf/IF/mtu",
    "net/ipv6/conf/IF/disable_ipv6",
    "net/ipv6/conf/IF/stable_secret",
    "net/ipv6/neigh/IF/retrans_time_ms",
    "net/ipv4/ip_local_port_range",
    "net/ipv4/tcp_rmem",
    "net/ipv4/tcp_congestion_control",
    "net/ipv4/ip_forward",
    "net/core/somaxconn",
    "net/core/netdev_rss_key",
    "net/unix/max_dgram_qlen",
    // Not what this is about
    "kernel/domainname",
    "user/max_net_namespaces",
];

const VALUES: &[&str] = &[
    "0",
    "1",
    "2",
    "1\n",
    " 1",
    "1 ",
    "1\t \r\n",
    "\n1",
    "\n",
    "",
    " ",
    "-1",
    "0x1",
    "1280",
    "1500\n",
    "2000 3000",
    "2000\t3000\n",
    "2000    3000",
    "4096 131072 6291456",
    "4096\t131072\t6291456 \n",
    "cubic",
    "reno\n",
    "reno\0cubic",
    "nobody knows it",
    "2001:db8::1:2:3:4",
    "12abc",
];

const INTERFACES: &[&str] = &["all", "default", "lo", "dummy0", "fifteen-letters"];

type Event = std::result::Result<(i32, String, String, String, String), Option<Errno>>;

/// What networkd gets to know
fn events<F: AsFd>(rb: &RingBuffer<F>) -> Vec<Event> {
    let mut events = Vec::new();
    rb.consume(|data| {
        assert_eq!(data.len(), EVENT_SIZE);
        match SysctlWriteEvent::parse(data) {
            Ok(Some(e)) => events.push(Ok((e.pid, e.comm, e.path, e.current, e.newvalue))),
            Ok(None) => {}
            Err(e) => events.push(Err(e)),
        }
        Ok(())
    })
    .unwrap();
    events
}

/// The other process that writes: gets lines with a path and a value in hexadecimal, and answers each.
fn write_what_is_asked_for() {
    let mut line = String::new();
    while std::io::stdin().read_line(&mut line).unwrap() > 0 {
        let mut words = line.trim_end().split('|');
        let mut next = || words.next().unwrap();
        let (comm, path, offset) = (next(), next(), next().parse().unwrap());
        let value = sd_basic::hexdecoct::unhexmem(next()).unwrap();
        std::fs::write("/proc/thread-self/comm", comm).unwrap();
        if let Ok(f) = File::options().write(true).open(path) {
            // Many are refused, after the programs have seen them.
            let _ = f.write_at(&value, offset);
        }
        println!("done");
        line.clear();
    }
}

#[test]
#[ignore = "needs root, a kernel of its own, $PRISTINE and $LIBBPF"]
fn reports_as_upstream() {
    if std::env::var_os("SYSCTL_WRITER").is_some() {
        return write_what_is_asked_for();
    }
    let our_cgroup_map = bpf_map_new("cgroup_map", BPF_MAP_TYPE_CGROUP_ARRAY, 4, 4, 1, 0).unwrap();
    let our_events =
        bpf_map_new("written_sysctls", BPF_MAP_TYPE_RINGBUF, 0, 0, 256 * 1024, 0).unwrap();
    let spec = ProgramSpec {
        prog_type: BPF_PROG_TYPE_CGROUP_SYSCTL,
        name: "sysctl_monitor",
        expected_attach_type: BPF_CGROUP_SYSCTL,
        ..Default::default()
    };
    let ours = bpf_prog_load(
        &spec,
        &sysctl_monitor_program(our_cgroup_map.as_fd(), our_events.as_fd()),
    )
    .unwrap();
    let theirs = Object::open("systemd-networkd", &["sysctl_monitor", "written_sysctls"]).load();

    let before = cg_pid_get_path(0).unwrap();
    // Writes from the second one are networkd's own.
    let cgroups = [
        "/test-sysctl.scope",
        "/test-sysctl.scope/networkd",
        "/test-sysctl.scope/other",
    ];
    let fds = cgroups.map(|c| {
        cg_create(c).unwrap();
        cg_path_open(c).unwrap()
    });
    for map in [our_cgroup_map.as_fd(), theirs.map_fd("cgroup_map")] {
        bpf_map_update_element(map, &0u32, &fds[1].as_raw_fd()).unwrap();
    }
    let _links = [ours.as_fd(), theirs.program_fd("sysctl_monitor")]
        .map(|p| bpf_program_attach_cgroup(p, fds[0].as_fd(), BPF_CGROUP_SYSCTL).unwrap());
    let rings = (
        RingBuffer::new(our_events.as_fd()).unwrap(),
        RingBuffer::new(theirs.map_fd("written_sysctls")).unwrap(),
    );

    // In a network namespace of its own, with interfaces.
    let mut writers = [cgroups[1], cgroups[2]].map(|cgroup| {
        let script = "ip link set lo up; ip link add dummy0 type dummy; ip link add fifteen-letters type dummy; \
                      exec \"$0\" --ignored --exact --nocapture networkd_sysctl_monitor::oracle::reports_as_upstream";
        cg_attach(cgroup, 0).unwrap();
        let mut child = Command::new("unshare")
            .args(["--net", "--mount", "sh", "-c", script])
            .arg(std::env::current_exe().unwrap())
            .env("SYSCTL_WRITER", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        cg_attach(&before, 0).unwrap();
        let mut stdout = child.stdout.take().unwrap();
        // What the test harness prints comes first.
        let mut wait = move || {
            let mut b = [0];
            let mut last = Vec::new();
            while !last.ends_with(b"done\n") {
                stdout.read_exact(&mut b).unwrap();
                last.push(b[0]);
            }
        };
        let mut stdin = child.stdin.take().unwrap();
        let pid = child.id() as i32;
        let write = Box::new(move |line: &str| {
            stdin.write_all(line.as_bytes()).unwrap();
            wait();
        }) as Box<dyn FnMut(&str)>;
        (child, pid, write)
    });

    let mut r = Random::default();
    let (mut n, mut reported, mut errors) = (0, 0, 0);
    let mut differences = Vec::new();
    // The interfaces have to be there.
    for (_, _, write) in &mut writers {
        write("x|/dev/null|0|00\n");
    }
    events(&rings.0);
    events(&rings.1);
    for _ in 0..rounds(5000) {
        let path = r.one_of(PATHS).replace("IF", r.one_of(INTERFACES));
        let mut value = r.one_of(VALUES).as_bytes().to_vec();
        match r.below(20) {
            0 => value.resize([158, 159, 160, 161, 5000][r.below(5)], b'1'),
            1 => value.push(0xff),
            2 => value.extend([b' '; 170]),
            _ => {}
        }
        let offset = if r.below(20) == 0 { 1 + r.below(3) } else { 0 };
        let comm = r.one_of(&[
            "sysctl",
            "with space",
            "a",
            "fifteen-letters",
            "brackets[1]",
        ]);
        let own = r.below(10) == 0;
        let (_, pid, write) = &mut writers[usize::from(!own)];
        write(&format!(
            "{comm}|/proc/sys/{path}|{offset}|{}\n",
            sd_basic::hexdecoct::hexmem(&value)
        ));
        let (ours, theirs) = (events(&rings.0), events(&rings.1));
        n += 1;
        reported += theirs.iter().filter(|e| e.is_ok()).count();
        errors += theirs.iter().filter(|e| e.is_err()).count();
        assert!(!own || theirs.is_empty());
        for e in theirs.iter().flatten() {
            assert_eq!((e.0, e.1.as_str(), &e.2), (*pid, comm, &path));
        }
        if ours != theirs {
            differences.push(format!(
                "{path}: {value:?} at {offset}: upstream {theirs:?}, ours {ours:?}"
            ));
        }
    }
    for (mut child, _, write) in writers {
        // That closes its standard input.
        drop(write);
        child.wait().unwrap();
    }
    let _ = cg_trim(cgroups[0], true);
    println!(
        "sysctl-monitor: {n} writes, {reported} reported, {errors} errors, {} differ",
        differences.len()
    );
    assert!(differences.is_empty(), "{}", differences.join("\n"));
    assert!(reported > n / 10 && errors > 0);
}
