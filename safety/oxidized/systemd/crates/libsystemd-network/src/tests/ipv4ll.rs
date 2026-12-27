//! After upstream's test-ipv4ll.c, and what follows the first probe.

use std::net::Ipv4Addr;
use std::os::fd::{AsRawFd, OwnedFd};
use std::rc::Rc;

use nix::sys::socket::{MsgFlags, recv, send};
use sd_basic::Errno;
use sd_basic::ether_addr_util::EtherAddr;
use sd_basic::time::{USEC_INFINITY, USEC_PER_MSEC};
use sd_event::{EventLoop, HasEventLoop};

use crate::arp_util::{ETHER_ARP_SIZE, TEST_FD};
use crate::sd_ipv4acd::{Ipv4Acd, Ipv4AcdEvent};
use crate::sd_ipv4ll::{Ipv4LL, Ipv4LLEvent};

const MAC_ADDR: EtherAddr = *b"ABC123";
const OTHER_MAC: EtherAddr = *b"ABC124";
const ADDRESS: Ipv4Addr = Ipv4Addr::new(169, 254, 1, 2);

struct State {
    event: EventLoop<State>,
    events: Vec<Ipv4LLEvent>,
}

impl HasEventLoop for State {
    fn event_loop(&mut self) -> &mut EventLoop<Self> {
        &mut self.event
    }
}

impl State {
    fn new() -> Self {
        Self {
            event: EventLoop::new().unwrap(),
            events: Vec::new(),
        }
    }

    fn run(&mut self) {
        while !sd_event::run(self, USEC_INFINITY).unwrap() {}
    }
}

/// Reads one packet: the addresses of the sender and the target.
fn receive(fd: &OwnedFd) -> Result<(EtherAddr, Ipv4Addr, Ipv4Addr), Errno> {
    let mut arp = [0; ETHER_ARP_SIZE + 1];
    let n = recv(fd.as_raw_fd(), &mut arp, MsgFlags::empty())?;
    assert_eq!(
        (n, &arp[..8]),
        (ETHER_ARP_SIZE, &[0, 1, 8, 0, 6, 4, 0, 1][..])
    );
    let address = |at: usize| Ipv4Addr::from(<[u8; 4]>::try_from(&arp[at..at + 4]).unwrap());
    Ok((arp[8..14].try_into().unwrap(), address(14), address(24)))
}

fn send_arp(fd: &OwnedFd, op: u8, mac: EtherAddr, spa: Ipv4Addr, tpa: Ipv4Addr) {
    let packet = [
        &[0, 1, 8, 0, 6, 4, 0, op],
        &mac[..],
        &spa.octets(),
        &[0; 6],
        &tpa.octets(),
    ]
    .concat();
    assert_eq!(
        send(fd.as_raw_fd(), &packet, MsgFlags::empty()),
        Ok(ETHER_ARP_SIZE)
    );
}

#[test]
fn public_api_setters() {
    let mut m = State::new();
    let ll = Ipv4LL::<State>::new();
    ll.attach_event(0).unwrap();
    assert_eq!(ll.attach_event(0), Err(Errno::EBUSY));

    for (address, expected) in [
        ([0, 0, 0, 0], Err(Errno::EINVAL)),
        ([169, 254, 0, 0], Err(Errno::EINVAL)),
        ([169, 254, 0, 0xff], Err(Errno::EINVAL)),
        ([169, 254, 0xf0, 0xff], Ok(())),
        ([169, 254, 0xff, 0xff], Err(Errno::EINVAL)),
    ] {
        assert_eq!(
            ll.set_address(&mut m, address.into()),
            expected,
            "{address:?}"
        );
    }
    ll.set_address_seed(0).unwrap();
    assert_eq!(ll.set_mac(&mut m, [0; 6]), Err(Errno::EINVAL));
    ll.set_mac(&mut m, MAC_ADDR).unwrap();
    for ifindex in [-1, -99] {
        assert_eq!(ll.set_ifindex(ifindex), Err(Errno::EINVAL));
    }
    ll.set_ifindex(1).unwrap();
    assert_eq!(ll.get_address(), Err(Errno::ENOENT));
}

fn basic_request(start_address: Option<Ipv4Addr>) {
    let mut m = State::new();
    let ll = Ipv4LL::new();
    if let Some(address) = start_address {
        ll.set_address(&mut m, address).unwrap();
    }
    assert_eq!(ll.start(&mut m), Err(Errno::EINVAL));
    ll.attach_event(0).unwrap();
    assert_eq!(ll.start(&mut m), Err(Errno::EINVAL));
    ll.set_mac(&mut m, MAC_ADDR).unwrap();
    assert_eq!(ll.start(&mut m), Err(Errno::EINVAL));
    ll.set_callback(Some(Rc::new(|m: &mut State, _, event| {
        m.events.push(event)
    })));
    assert_eq!(ll.start(&mut m), Err(Errno::EINVAL));
    ll.set_ifindex(1).unwrap();
    assert_eq!(ll.start(&mut m), Ok(true));
    let fd = TEST_FD.take().unwrap();

    m.run();
    assert_eq!(ll.start(&mut m), Ok(false));
    assert!(ll.is_running());
    assert_eq!(ll.set_ifindex(2), Err(Errno::EBUSY));
    assert_eq!(ll.set_address_seed(1), Err(Errno::EBUSY));

    // Three probes, and two announcements.
    m.run();
    let (mac, sender, address) = receive(&fd).unwrap();
    assert_eq!((mac, sender), (MAC_ADDR, Ipv4Addr::UNSPECIFIED));
    assert!(start_address.is_none_or(|a| a == address));
    for _ in 0..2 {
        m.run();
        assert_eq!(receive(&fd), Ok((MAC_ADDR, sender, address)));
    }
    assert!(m.events.is_empty());
    m.run();
    assert_eq!(receive(&fd), Ok((MAC_ADDR, address, address)));
    assert_eq!(m.events, [Ipv4LLEvent::Bind]);
    assert_eq!(ll.get_address(), Ok(address));
    m.run();
    assert_eq!(receive(&fd), Ok((MAC_ADDR, address, address)));
    m.run();
    assert_eq!(receive(&fd).err(), Some(Errno::EAGAIN));
    assert!(ll.is_running());

    ll.stop(&mut m);
    ll.stop(&mut m);
    assert_eq!(m.events, [Ipv4LLEvent::Bind, Ipv4LLEvent::Stop]);
    assert_eq!(ll.get_address(), Err(Errno::ENOENT));
}

#[test]
fn basic_request_any() {
    basic_request(None);
}

#[test]
fn basic_request_start_address() {
    basic_request(Some(ADDRESS));
}

#[test]
fn seed_decides_about_the_address() {
    let first_two = |seed: Option<u64>, mac| {
        let mut m = State::new();
        let ll = Ipv4LL::<State>::new();
        ll.attach_event(0).unwrap();
        ll.set_ifindex(1).unwrap();
        ll.set_mac(&mut m, mac).unwrap();
        if let Some(seed) = seed {
            ll.set_address_seed(seed).unwrap();
        }
        ll.start(&mut m).unwrap();
        let mut addresses = Vec::new();
        for _ in 0..2 {
            let fd = TEST_FD.take().unwrap();
            m.run();
            m.run();
            let address = receive(&fd).unwrap().2;
            addresses.push(address);
            // A conflict makes it try the next one, without a word.
            send_arp(&fd, 2, OTHER_MAC, address, address);
            m.run();
        }
        ll.free(&mut m);
        addresses
    };
    // What upstream's test-ipv4ll-manual picks.
    let mac = [2, 0, 0, 0, 0, 0x10];
    assert_eq!(
        first_two(None, mac),
        [
            Ipv4Addr::new(169, 254, 49, 236),
            Ipv4Addr::new(169, 254, 121, 38)
        ]
    );
    let seeded = first_two(Some(7), mac);
    assert_eq!(seeded[0], Ipv4Addr::new(169, 254, 78, 49));
    assert_eq!(seeded, first_two(Some(7), OTHER_MAC));
    assert_ne!(first_two(None, MAC_ADDR), first_two(None, OTHER_MAC));
}

fn start_acd(m: &mut State) -> (Rc<Ipv4Acd<State>>, OwnedFd) {
    let acd = Ipv4Acd::new();
    acd.attach_event(0).unwrap();
    acd.set_ifindex(1).unwrap();
    acd.set_mac(m, MAC_ADDR).unwrap();
    acd.set_address(m, ADDRESS).unwrap();
    acd.set_callback(Some(Rc::new(|m: &mut State, _, event| {
        m.events.push(event)
    })));
    acd.set_timeout(USEC_PER_MSEC);
    acd.start(m, true).unwrap();
    assert_eq!(acd.start(m, true), Err(Errno::EBUSY));
    (acd, TEST_FD.take().unwrap())
}

fn run_until_bound(m: &mut State, acd: &Ipv4Acd<State>, fd: &OwnedFd) {
    while !acd.is_bound() {
        m.run();
    }
    for _ in 0..4 {
        receive(fd).unwrap();
    }
    assert_eq!(std::mem::take(&mut m.events), [Ipv4AcdEvent::Bind]);
}

#[test]
fn defends_once() {
    let mut m = State::new();
    let (acd, fd) = start_acd(&mut m);
    run_until_bound(&mut m, &acd, &fd);

    // Asking for the address is no conflict once it is ours, using it is.
    send_arp(&fd, 1, OTHER_MAC, Ipv4Addr::UNSPECIFIED, ADDRESS);
    m.run();
    assert_eq!(receive(&fd).err(), Some(Errno::EAGAIN));
    send_arp(&fd, 2, OTHER_MAC, ADDRESS, ADDRESS);
    m.run();
    assert_eq!(receive(&fd), Ok((MAC_ADDR, ADDRESS, ADDRESS)));
    assert!(m.events.is_empty() && acd.is_bound());

    send_arp(&fd, 2, OTHER_MAC, ADDRESS, ADDRESS);
    m.run();
    assert_eq!(m.events, [Ipv4AcdEvent::Conflict]);
    assert!(!acd.is_running());
    acd.stop(&mut m);
    assert_eq!(m.events.len(), 1);
}

#[test]
fn probes_of_others() {
    let mut m = State::new();
    let (acd, fd) = start_acd(&mut m);
    acd.set_check_mac_callback(Some(Rc::new(|_, _, mac| *mac == OTHER_MAC)));
    m.run();
    // Not about this address, neither a probe nor a use of it, from an interface of ours, and too short.
    let other = Ipv4Addr::new(169, 254, 9, 9);
    send_arp(&fd, 1, *b"ABC125", Ipv4Addr::UNSPECIFIED, other);
    send_arp(&fd, 1, *b"ABC125", other, ADDRESS);
    send_arp(&fd, 2, *b"ABC125", Ipv4Addr::UNSPECIFIED, ADDRESS);
    send_arp(&fd, 1, OTHER_MAC, Ipv4Addr::UNSPECIFIED, ADDRESS);
    send(fd.as_raw_fd(), &[0; 27], MsgFlags::empty()).unwrap();
    run_until_bound(&mut m, &acd, &fd);

    acd.free(&mut m);
    assert!(m.events.is_empty() && !acd.is_running());

    acd.start(&mut m, true).unwrap();
    let fd = TEST_FD.take().unwrap();
    send_arp(&fd, 1, *b"ABC125", Ipv4Addr::UNSPECIFIED, ADDRESS);
    while m.events.is_empty() {
        m.run();
    }
    assert_eq!(m.events, [Ipv4AcdEvent::Conflict]);
}

#[test]
fn starts_over_with_another_address() {
    let mut m = State::new();
    let (acd, fd) = start_acd(&mut m);
    run_until_bound(&mut m, &acd, &fd);
    let other = Ipv4Addr::new(169, 254, 9, 9);
    assert_eq!(
        acd.set_address(&mut m, Ipv4Addr::UNSPECIFIED),
        Err(Errno::EINVAL)
    );
    acd.set_address(&mut m, ADDRESS).unwrap();
    assert!(acd.is_bound());
    acd.set_address(&mut m, other).unwrap();
    assert!(acd.is_running() && !acd.is_bound());
    assert_eq!(acd.get_address(), other);
    m.run();
    m.run();
    assert_eq!(receive(&fd), Ok((MAC_ADDR, Ipv4Addr::UNSPECIFIED, other)));
    acd.stop(&mut m);
    assert_eq!(m.events, [Ipv4AcdEvent::Stop]);
}
