//! Names of hosts: `/etc/hosts`, and then the servers in `/etc/resolv.conf`. With systemd-resolved that is its stub at 127.0.0.53, which knows
//! everything that its NSS module does, and the names of local containers. There are no other modules.
use crate::util::{number, sys, File, Line};
use core::ffi::{c_char, c_int, c_void, CStr};
use core::fmt::Write as _;
use core::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use core::ptr::{null, null_mut};
use libc::{addrinfo, sockaddr, sockaddr_in, sockaddr_in6};

pub const EAI_ADDRFAMILY: c_int = -9;
const MAX_FILE: usize = 16 << 20;
const MAX_ADDRESSES: usize = 512;
const A: u16 = 1;
const PTR: u16 = 12;
const AAAA: u16 = 28;

/// A name in the form that packets have: each label with its length in front, and a zero at the end.
#[derive(Clone, Copy)]
struct Name {
    b: [u8; 256],
    len: usize,
}

impl Name {
    fn new(parts: &[&[u8]]) -> Option<Self> {
        let mut n = Self {
            b: [0; 256],
            len: 0,
        };
        for label in parts
            .iter()
            .flat_map(|p| p.strip_suffix(b".").unwrap_or(p).split(|c| *c == b'.'))
        {
            if label.is_empty() || label.len() > 63 || n.len + label.len() + 2 > 255 {
                return None;
            }
            n.b[n.len] = label.len() as u8;
            n.b[n.len + 1..n.len + 1 + label.len()].copy_from_slice(label);
            n.len += label.len() + 1;
        }
        n.len += 1;
        Some(n)
    }

    fn as_bytes(&self) -> &[u8] {
        &self.b[..self.len]
    }
}

#[derive(Clone, Copy)]
struct Addresses {
    list: [(IpAddr, u32); MAX_ADDRESSES],
    len: usize,
}

impl Addresses {
    const fn new() -> Self {
        Self {
            list: [(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0); MAX_ADDRESSES],
            len: 0,
        }
    }

    fn push(&mut self, a: IpAddr, scope: u32) {
        let new = (a, scope);
        if self.len < MAX_ADDRESSES && !self.list[..self.len].contains(&new) {
            self.list[self.len] = new;
            self.len += 1;
        }
    }
}

struct Config {
    servers: [(IpAddr, u32); 3],
    count: usize,
    timeout: i32,
    attempts: u32,
    dots: usize,
    file: Option<File>,
}

fn scope(s: &[u8]) -> Option<u32> {
    if let Some(n) = number(s).and_then(|n| u32::try_from(n).ok()) {
        return Some(n);
    }
    let mut line = Line::new();
    line.push(s);
    // SAFETY: the line has a NUL at the end.
    match unsafe { crate::net::if_nametoindex(line.as_ptr()) } {
        0 => None,
        i => Some(i),
    }
}

/// `1.2.3.4`, `::1`, `fe80::1%eth0`
fn address(s: &[u8]) -> Option<(IpAddr, u32)> {
    let (ip, zone) = match s.iter().position(|c| *c == b'%') {
        Some(i) => (&s[..i], scope(&s[i + 1..])?),
        None => (s, 0),
    };
    let ip = core::str::from_utf8(ip).ok()?.parse::<IpAddr>().ok()?;
    (zone == 0 || ip.is_ipv6()).then_some((ip, zone))
}

fn words(line: &[u8]) -> impl Iterator<Item = &[u8]> {
    line.split(u8::is_ascii_whitespace)
        .filter(|w| !w.is_empty())
}

impl Config {
    unsafe fn read() -> Self {
        let local = (IpAddr::V4(Ipv4Addr::LOCALHOST), 0);
        let mut c = Self {
            servers: [local; 3],
            count: 0,
            timeout: 5000,
            attempts: 2,
            dots: 1,
            file: None,
        };
        c.file = File::read(c"/etc/resolv.conf".as_ptr(), 1 << 20);
        for line in c
            .file
            .iter()
            .flat_map(|f| f.as_bytes().split(|c| *c == b'\n'))
        {
            let mut w = words(line);
            match w.next() {
                Some(b"nameserver") if c.count < 3 => {
                    if let Some(a) = w.next().and_then(address) {
                        c.servers[c.count] = a;
                        c.count += 1;
                    }
                }
                Some(b"options") => {
                    for o in w {
                        let value = |name: &[u8]| o.strip_prefix(name).and_then(number);
                        if let Some(n) = value(b"ndots:") {
                            c.dots = n.min(15) as usize;
                        } else if let Some(n) = value(b"timeout:") {
                            c.timeout = n.clamp(1, 30) as i32 * 1000;
                        } else if let Some(n) = value(b"attempts:") {
                            c.attempts = n.clamp(1, 5) as u32;
                        }
                    }
                }
                _ => {}
            }
        }
        c.count = c.count.max(1);
        c
    }

    /// The domains of the last line that has some.
    fn search(&self) -> impl Iterator<Item = &[u8]> {
        let all = self.file.as_ref().map_or(&b""[..], File::as_bytes);
        let mut lines = all.rsplit(|c| *c == b'\n');
        let last = lines.find(|l| matches!(words(l).next(), Some(b"search" | b"domain")));
        last.into_iter().flat_map(|l| words(l).skip(1)).take(6)
    }
}

/// An address for the kernel, in the memory for the larger of the two kinds.
fn to_sockaddr((ip, scope): (IpAddr, u32), port: u16) -> (sockaddr_in6, u32) {
    // SAFETY: a structure of numbers.
    let mut a: sockaddr_in6 = unsafe { core::mem::zeroed() };
    match ip {
        IpAddr::V4(ip) => {
            // SAFETY: also one of numbers, and smaller.
            let v4 = unsafe { &mut *(&raw mut a).cast::<sockaddr_in>() };
            v4.sin_family = libc::AF_INET as u16;
            v4.sin_port = port.to_be();
            v4.sin_addr.s_addr = u32::from_ne_bytes(ip.octets());
            (a, size_of::<sockaddr_in>() as u32)
        }
        IpAddr::V6(ip) => {
            a.sin6_family = libc::AF_INET6 as u16;
            a.sin6_port = port.to_be();
            a.sin6_addr.s6_addr = ip.octets();
            a.sin6_scope_id = scope;
            (a, size_of::<sockaddr_in6>() as u32)
        }
    }
}

const MAX_PACKET: usize = 65_535;

/// Room for a question and the answer, on the heap.
struct Packet(*mut u8);

impl Packet {
    unsafe fn new() -> Option<Self> {
        let p = crate::malloc::malloc(MAX_PACKET + 2).cast::<u8>();
        (!p.is_null()).then_some(Self(p))
    }

    unsafe fn all(&mut self) -> &mut [u8] {
        core::slice::from_raw_parts_mut(self.0, MAX_PACKET + 2)
    }
}

impl Drop for Packet {
    fn drop(&mut self) {
        // SAFETY: it comes from malloc().
        unsafe { crate::malloc::free(self.0.cast()) }
    }
}

struct Question {
    b: [u8; 300],
    len: usize,
}

impl Question {
    fn new(name: &Name, kind: u16) -> Self {
        let mut id = [0_u8; 2];
        // SAFETY: two bytes for the kernel to write to.
        unsafe { sys!(libc::SYS_getrandom, id.as_mut_ptr(), 2, 0) };
        let mut q = Self {
            b: [0; 300],
            len: 12 + name.len + 4,
        };
        // One question, and please ask others for us.
        q.b[..12].copy_from_slice(&[id[0], id[1], 1, 0, 0, 1, 0, 0, 0, 0, 0, 0]);
        q.b[12..12 + name.len].copy_from_slice(name.as_bytes());
        q.b[12 + name.len..q.len].copy_from_slice(&[(kind >> 8) as u8, kind as u8, 0, 1]);
        q
    }

    fn as_bytes(&self) -> &[u8] {
        &self.b[..self.len]
    }

    /// Whether this is the answer to it, and not one that somebody has made up without knowing it.
    fn fits(&self, answer: &[u8]) -> bool {
        answer.len() >= self.len
            && answer[..2] == self.b[..2]
            && answer[2] & 0x80 != 0
            && answer[4..6] == [0, 1]
            && answer[12..self.len].eq_ignore_ascii_case(&self.b[12..self.len])
    }
}

unsafe fn wait(fd: isize, events: i16, ms: i32) -> bool {
    let mut p = libc::pollfd {
        fd: fd as c_int,
        events,
        revents: 0,
    };
    loop {
        match sys!(libc::SYS_poll, &raw mut p, 1, ms) {
            r if r == -(libc::EINTR as isize) => {}
            r => return r > 0,
        }
    }
}

/// The length of the answer, which is at the beginning of the packet.
unsafe fn ask(
    server: (IpAddr, u32),
    q: &Question,
    ms: i32,
    packet: &mut Packet,
    stream: bool,
) -> Option<usize> {
    let (a, len) = to_sockaddr(server, 53);
    let kind = if stream {
        libc::SOCK_STREAM
    } else {
        libc::SOCK_DGRAM
    };
    let fd = sys!(
        libc::SYS_socket,
        c_int::from(a.sin6_family),
        kind | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
        0
    );
    if fd < 0 {
        return None;
    }
    let r = exchange(fd, &a, len, q, ms, packet, stream);
    sys!(libc::SYS_close, fd);
    r
}

unsafe fn exchange(
    fd: isize,
    a: &sockaddr_in6,
    len: u32,
    q: &Question,
    ms: i32,
    packet: &mut Packet,
    stream: bool,
) -> Option<usize> {
    let r = sys!(libc::SYS_connect, fd, &raw const *a, len);
    if r < 0 && r != -(libc::EINPROGRESS as isize) {
        return None;
    }
    let all = packet.all();
    if !stream {
        if sys!(
            libc::SYS_sendto,
            fd,
            q.b.as_ptr(),
            q.len,
            libc::MSG_NOSIGNAL,
            0,
            0
        ) != q.len as isize
        {
            return None;
        }
        // Others may send something here as well, which must not end the wait.
        for _ in 0..16 {
            if !wait(fd, libc::POLLIN, ms) {
                return None;
            }
            let n = usize::try_from(sys!(
                libc::SYS_recvfrom,
                fd,
                all.as_mut_ptr(),
                all.len(),
                0,
                0,
                0
            ))
            .ok()?;
            if q.fits(&all[..n]) {
                return Some(n);
            }
        }
        return None;
    }
    if !wait(fd, libc::POLLOUT, ms) {
        return None;
    }
    let mut out = [0_u8; 302];
    out[..2].copy_from_slice(&(q.len as u16).to_be_bytes());
    out[2..2 + q.len].copy_from_slice(q.as_bytes());
    if sys!(
        libc::SYS_sendto,
        fd,
        out.as_ptr(),
        q.len + 2,
        libc::MSG_NOSIGNAL,
        0,
        0
    ) != (q.len + 2) as isize
    {
        return None;
    }
    let mut have = 0;
    loop {
        let want = if have < 2 {
            2
        } else {
            2 + usize::from(u16::from_be_bytes([all[0], all[1]]))
        };
        if have >= 2 && have == want {
            all.copy_within(2..have, 0);
            return q.fits(&all[..have - 2]).then_some(have - 2);
        }
        if !wait(fd, libc::POLLIN, ms) {
            return None;
        }
        let n = usize::try_from(sys!(
            libc::SYS_recvfrom,
            fd,
            all.as_mut_ptr().add(have),
            want - have,
            0,
            0,
            0
        ))
        .ok()?;
        if n == 0 {
            return None;
        }
        have += n;
    }
}

/// Behind a name, whose labels may be elsewhere in the packet. With `out` they are written there, with dots.
fn skip_name(p: &[u8], mut at: usize, mut out: Option<&mut Line>) -> Option<usize> {
    let mut end = None;
    for _ in 0..128 {
        let n = usize::from(*p.get(at)?);
        match n >> 6 {
            0 if n == 0 => return Some(end.unwrap_or(at + 1)),
            0 => {
                let label = p.get(at + 1..at + 1 + n)?;
                if let Some(out) = &mut out {
                    // Nothing that a terminal or a file would take for something else.
                    if !label
                        .iter()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
                    {
                        return None;
                    }
                    if out.len > 0 {
                        out.push(b".");
                    }
                    out.push(label);
                }
                at += 1 + n;
            }
            3 => {
                end = end.or(Some(at + 2));
                at = (n & 0x3f) << 8 | usize::from(*p.get(at + 1)?);
            }
            _ => return None,
        }
    }
    None
}

enum Answer {
    Found,
    /// The name is there, but not what we want of it.
    Nothing,
    /// There is something, of which nothing is about the name, or which makes no sense.
    Useless,
    NoName,
    Failed,
}

/// Whether the names at both places are the same. `None` if one is broken.
fn same_name(p: &[u8], mut a: usize, mut b: usize) -> Option<bool> {
    let label = |at: &mut usize| -> Option<&[u8]> {
        for _ in 0..128 {
            let n = usize::from(*p.get(*at)?);
            match n >> 6 {
                0 => {
                    let l = p.get(*at + 1..*at + 1 + n)?;
                    *at += 1 + n;
                    return Some(l);
                }
                3 => *at = (n & 0x3f) << 8 | usize::from(*p.get(*at + 1)?),
                _ => return None,
            }
        }
        None
    };
    for _ in 0..128 {
        let (x, y) = (label(&mut a)?, label(&mut b)?);
        if !x.eq_ignore_ascii_case(y) {
            return Some(false);
        }
        if x.is_empty() {
            return Some(true);
        }
    }
    None
}

/// Every record of the kind that we have asked for, if it is about the name, or about one that an alias before it leads to. Whatever else a server
/// adds is none of its business. How many there are, or `None` if a part of the answer is broken.
fn records(p: &[u8], kind: u16, mut each: impl FnMut(&[u8], usize)) -> Option<usize> {
    const CNAME: u16 = 5;
    let count = u16::from_be_bytes([p[6], p[7]]);
    let (mut found, mut owner) = (0, 12);
    let mut at = skip_name(p, 12, None)? + 4;
    for _ in 0..count {
        let name = at;
        at = skip_name(p, at, None)?;
        let head = p.get(at..at + 10)?;
        let len = usize::from(u16::from_be_bytes([head[8], head[9]]));
        at += 10;
        let data = p.get(at..at + len)?;
        let is = u16::from_be_bytes([head[0], head[1]]);
        if head[2..4] == [0, 1] && (is == kind || is == CNAME) && same_name(p, name, owner)? {
            if is == CNAME {
                owner = at;
            } else if match kind {
                A => len == 4,
                AAAA => len == 16,
                _ => true,
            } {
                each(data, at);
                found += 1;
            }
        }
        at += len;
    }
    Some(found)
}

fn parse(p: &[u8], kind: u16, each: impl FnMut(&[u8], usize)) -> Answer {
    match p[3] & 15 {
        0 => {}
        3 => return Answer::NoName,
        _ => return Answer::Failed,
    }
    if p[6..8] == [0, 0] {
        return Answer::Nothing;
    }
    // Nothing of it counts if the end is broken, so look at all of it first.
    if records(p, kind, |_, _| ()).unwrap_or(0) == 0 {
        return Answer::Useless;
    }
    records(p, kind, each);
    Answer::Found
}

unsafe fn query(
    c: &Config,
    name: &Name,
    kind: u16,
    packet: &mut Packet,
    mut each: impl FnMut(&[u8], &[u8], usize),
) -> Answer {
    let q = Question::new(name, kind);
    for _ in 0..c.attempts {
        for server in &c.servers[..c.count] {
            let Some(mut n) = ask(*server, &q, c.timeout, packet, false) else {
                continue;
            };
            if packet.all()[2] & 2 != 0 {
                // It was too long for a datagram.
                match ask(*server, &q, c.timeout, packet, true) {
                    Some(m) => n = m,
                    None => continue,
                }
            }
            let p = &packet.all()[..n];
            match parse(p, kind, |data, at| each(p, data, at)) {
                Answer::Failed => {}
                a => return a,
            }
        }
    }
    Answer::Failed
}

unsafe fn lookup(c: &Config, name: &Name, families: [bool; 2], out: &mut Addresses) -> Answer {
    let Some(mut packet) = Packet::new() else {
        return Answer::Failed;
    };
    let (mut failed, mut missing, mut useless) = (false, false, false);
    for (kind, wanted) in [(AAAA, families[1]), (A, families[0])] {
        if !wanted {
            continue;
        }
        let r = query(c, name, kind, &mut packet, |_, data, _| {
            if let Ok(b) = <[u8; 4]>::try_from(data) {
                out.push(IpAddr::V4(b.into()), 0);
            } else if let Ok(b) = <[u8; 16]>::try_from(data) {
                out.push(IpAddr::V6(b.into()), 0);
            }
        });
        match r {
            Answer::Found => {}
            Answer::Nothing => {}
            Answer::Useless => useless = true,
            Answer::NoName => missing = true,
            Answer::Failed => failed = true,
        }
    }
    if out.len > 0 {
        Answer::Found
    } else if useless {
        Answer::Useless
    } else if missing {
        Answer::NoName
    } else if failed {
        Answer::Failed
    } else {
        Answer::Nothing
    }
}

/// 0 or an error of getaddrinfo().
unsafe fn search(name: &[u8], families: [bool; 2], out: &mut Addresses) -> c_int {
    if let Some(hosts) = File::read(c"/etc/hosts".as_ptr(), MAX_FILE) {
        for line in hosts.as_bytes().split(|c| *c == b'\n') {
            let line = line.split(|c| *c == b'#').next().unwrap_or(b"");
            let mut w = words(line);
            // glibc does not know interfaces here.
            let ip = w.next().filter(|a| !a.contains(&b'%'));
            let Some((ip, zone)) = ip.and_then(address) else {
                continue;
            };
            if families[usize::from(ip.is_ipv6())] && w.any(|n| n.eq_ignore_ascii_case(name)) {
                out.push(ip, zone);
            }
        }
        if out.len > 0 {
            return 0;
        }
    }
    // RFC 6761: these are always this machine.
    let bare = name.strip_suffix(b".").unwrap_or(name);
    if bare.eq_ignore_ascii_case(b"localhost")
        || bare.len() > 10 && bare[bare.len() - 10..].eq_ignore_ascii_case(b".localhost")
    {
        if families[1] {
            out.push(IpAddr::V6(Ipv6Addr::LOCALHOST), 0);
        }
        if families[0] {
            out.push(IpAddr::V4(Ipv4Addr::LOCALHOST), 0);
        }
        return 0;
    }
    // A host has no other name than this, whatever the servers say.
    if name.starts_with(b"-")
        || !name
            .iter()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b'.'))
    {
        return libc::EAI_NONAME;
    }
    let c = Config::read();
    // `Ok` is the end of the search.
    let mut attempt = |parts: &[&[u8]]| -> Result<c_int, c_int> {
        let Some(name) = Name::new(parts) else {
            return Err(libc::EAI_NONAME);
        };
        match lookup(&c, &name, families, out) {
            Answer::Found => Ok(0),
            // glibc says one thing for both families, and the other for one.
            Answer::Useless if families == [true; 2] => Ok(libc::EAI_NONAME),
            Answer::Useless => Ok(libc::EAI_NODATA),
            Answer::Failed => Err(libc::EAI_AGAIN),
            Answer::Nothing => Err(libc::EAI_NODATA),
            Answer::NoName => Err(libc::EAI_NONAME),
        }
    };
    let whole = name.ends_with(b".");
    let dots = name.iter().filter(|c| **c == b'.').count();
    // What became of the name as it is says more than what became of it in a domain.
    let mut as_it_is = None;
    if whole || dots >= c.dots {
        match attempt(&[name]) {
            Ok(end) => return end,
            Err(e) => as_it_is = Some(e),
        }
    }
    let mut worst = libc::EAI_NONAME;
    if !whole {
        for domain in c.search().filter(|d| *d != b".") {
            match attempt(&[name, domain]) {
                Ok(end) => return end,
                Err(e) if worst == libc::EAI_NONAME || e == libc::EAI_AGAIN => worst = e,
                Err(_) => {}
            }
        }
        if as_it_is.is_none() {
            match attempt(&[name]) {
                Ok(end) => return end,
                Err(e) if worst == libc::EAI_NONAME || e == libc::EAI_AGAIN => worst = e,
                Err(_) => {}
            }
        }
    }
    as_it_is.unwrap_or(worst)
}

/// The name of an address.
pub unsafe fn name_of(a: &sockaddr) -> Option<Line> {
    let ip = match c_int::from(a.sa_family) {
        libc::AF_INET => IpAddr::V4(
            (*(&raw const *a).cast::<sockaddr_in>())
                .sin_addr
                .s_addr
                .to_ne_bytes()
                .into(),
        ),
        _ => IpAddr::V6(
            (*(&raw const *a).cast::<sockaddr_in6>())
                .sin6_addr
                .s6_addr
                .into(),
        ),
    };
    let mut line = Line::new();
    if let Some(hosts) = File::read(c"/etc/hosts".as_ptr(), MAX_FILE) {
        for l in hosts.as_bytes().split(|c| *c == b'\n') {
            let mut w = words(l.split(|c| *c == b'#').next().unwrap_or(b""));
            if w.next()
                .and_then(address)
                .is_some_and(|(found, _)| found == ip)
            {
                if let Some(name) = w.next() {
                    line.push(name);
                    return Some(line);
                }
            }
        }
    }
    let mut text = Line::new();
    match ip {
        IpAddr::V4(ip) => {
            let [a, b, c, d] = ip.octets();
            let _ = write!(text, "{d}.{c}.{b}.{a}.in-addr.arpa");
        }
        IpAddr::V6(ip) => {
            for b in ip.octets().iter().rev() {
                let _ = write!(text, "{:x}.{:x}.", b & 15, b >> 4);
            }
            text.push(b"ip6.arpa");
        }
    }
    let name = Name::new(&[text.as_bytes()])?;
    let mut packet = Packet::new()?;
    let r = query(&Config::read(), &name, PTR, &mut packet, |p, _, at| {
        if line.len == 0 && skip_name(p, at, Some(&mut line)).is_none() {
            line = Line::new();
        }
    });
    (matches!(r, Answer::Found) && line.len > 0).then_some(line)
}

/// The first the ones that we can reach, and of these those with IPv6. A socket finds that out without sending anything.
unsafe fn order(all: &mut Addresses) {
    let mut key = [0_u8; MAX_ADDRESSES];
    for (k, a) in key.iter_mut().zip(&all.list[..all.len]) {
        let (sa, len) = to_sockaddr(*a, 53);
        let fd = sys!(
            libc::SYS_socket,
            c_int::from(sa.sin6_family),
            libc::SOCK_DGRAM | libc::SOCK_CLOEXEC,
            0
        );
        let reachable = fd >= 0 && sys!(libc::SYS_connect, fd, &raw const sa, len) == 0;
        if fd >= 0 {
            sys!(libc::SYS_close, fd);
        }
        *k = u8::from(!reachable) * 2 + u8::from(a.0.is_ipv4());
    }
    // Few, and those that are equal must stay in the order that the server has given them.
    for i in 1..all.len {
        let mut k = i;
        while k > 0 && key[k - 1] > key[k] {
            key.swap(k - 1, k);
            all.list.swap(k - 1, k);
            k -= 1;
        }
    }
}

/// One entry of the result, with what it points to.
#[repr(C)]
struct Entry {
    info: addrinfo,
    address: sockaddr_in6,
}

const KINDS: [(c_int, c_int); 3] = [
    (libc::SOCK_STREAM, libc::IPPROTO_TCP),
    (libc::SOCK_DGRAM, libc::IPPROTO_UDP),
    (libc::SOCK_RAW, libc::IPPROTO_IP),
];

/// The line of `/etc/services` for which `is` holds: the names that it has, the port, and the protocol.
unsafe fn service_line(
    is: impl Fn(&mut dyn Iterator<Item = &[u8]>, u16, &[u8]) -> bool,
) -> Option<(Line, u16)> {
    let file = File::read(c"/etc/services".as_ptr(), MAX_FILE)?;
    for line in file.as_bytes().split(|c| *c == b'\n') {
        let line = line.split(|c| *c == b'#').next().unwrap_or(b"");
        let mut w = words(line);
        let (Some(name), Some(port)) = (w.next(), w.next()) else {
            continue;
        };
        let mut port = port.splitn(2, |c| *c == b'/');
        let number = port.next().and_then(number);
        let (Some(n), Some(protocol)) = (number, port.next()) else {
            continue;
        };
        let Ok(n) = u16::try_from(n) else { continue };
        if is(&mut core::iter::once(name).chain(w), n, protocol) {
            let mut first = Line::new();
            first.push(name);
            return Some((first, n));
        }
    }
    None
}

/// What people call the service at a port.
pub unsafe fn service_of(port: u16, datagram: bool) -> Option<Line> {
    let wanted: &[u8] = if datagram { b"udp" } else { b"tcp" };
    service_line(|_, n, protocol| n == port && protocol == wanted).map(|s| s.0)
}

/// The ports for each of [`KINDS`]. A name may be known for one of them only, and never for a raw socket.
unsafe fn ports(service: &[u8], numeric: bool) -> Option<[Option<u16>; 3]> {
    if let Some(n) = number(service) {
        return Some([Some(u16::try_from(n).ok()?); 3]);
    }
    if numeric {
        return None;
    }
    let find = |wanted: &[u8]| {
        service_line(|mut names, _, protocol| {
            protocol == wanted && Iterator::any(&mut names, |n| n == service)
        })
        .map(|s| s.1)
    };
    Some([find(b"tcp"), find(b"udp"), None])
}

unsafe fn results(
    all: &Addresses,
    hints: &addrinfo,
    ports: [Option<u16>; 3],
    name: Option<&[u8]>,
) -> *mut addrinfo {
    let mut first = null_mut::<addrinfo>();
    let mut last = null_mut::<addrinfo>();
    for a in &all.list[..all.len] {
        for ((kind, protocol), port) in KINDS.into_iter().zip(ports) {
            let Some(port) = port else { continue };
            if (hints.ai_socktype != 0 && hints.ai_socktype != kind)
                || (hints.ai_protocol != 0
                    && hints.ai_protocol != protocol
                    && kind != libc::SOCK_RAW)
            {
                continue;
            }
            let e = crate::malloc::calloc(1, size_of::<Entry>()).cast::<Entry>();
            if e.is_null() {
                freeaddrinfo(first);
                return null_mut();
            }
            let (address, len) = to_sockaddr(*a, port);
            (*e).address = address;
            (*e).info.ai_family = c_int::from(address.sin6_family);
            (*e).info.ai_socktype = kind;
            (*e).info.ai_protocol = if hints.ai_protocol != 0 {
                hints.ai_protocol
            } else {
                protocol
            };
            (*e).info.ai_addrlen = len;
            (*e).info.ai_addr = (&raw mut (*e).address).cast();
            if first.is_null() {
                if let Some(name) = name {
                    (*e).info.ai_canonname = crate::mem::strndup(name.as_ptr().cast(), name.len());
                }
                first = e.cast();
            } else {
                (*last).ai_next = e.cast();
            }
            last = e.cast();
        }
    }
    first
}

#[no_mangle]
pub unsafe extern "C" fn getaddrinfo(
    node: *const c_char,
    service: *const c_char,
    hints: *const addrinfo,
    out: *mut *mut addrinfo,
) -> c_int {
    let hints = if hints.is_null() {
        core::mem::zeroed()
    } else {
        *hints
    };
    if node.is_null() && service.is_null() {
        return libc::EAI_NONAME;
    }
    if !matches!(
        hints.ai_family,
        libc::AF_UNSPEC | libc::AF_INET | libc::AF_INET6
    ) {
        return libc::EAI_FAMILY;
    }
    let numeric = hints.ai_flags & libc::AI_NUMERICSERV != 0;
    let wanted = if service.is_null() {
        Some([Some(0); 3])
    } else {
        ports(crate::util::bytes(service), numeric)
    };
    let Some(ports) = wanted else {
        return if numeric {
            libc::EAI_NONAME
        } else {
            libc::EAI_SERVICE
        };
    };
    let fits = |((kind, _), port): &((c_int, c_int), Option<u16>)| {
        port.is_some() && (hints.ai_socktype == 0 || hints.ai_socktype == *kind)
    };
    if !KINDS.into_iter().zip(ports).any(|k| fits(&k)) {
        return libc::EAI_SERVICE;
    }
    let families = [
        hints.ai_family != libc::AF_INET6,
        hints.ai_family != libc::AF_INET,
    ];
    let mut all = Addresses::new();
    let mut name = None;
    if node.is_null() {
        let passive = hints.ai_flags & libc::AI_PASSIVE != 0;
        // In the order of glibc.
        for v6 in [!passive, passive] {
            if families[usize::from(v6)] {
                all.push(
                    match (v6, passive) {
                        (true, true) => IpAddr::V6(Ipv6Addr::UNSPECIFIED),
                        (true, false) => IpAddr::V6(Ipv6Addr::LOCALHOST),
                        (false, true) => IpAddr::V4(Ipv4Addr::UNSPECIFIED),
                        (false, false) => IpAddr::V4(Ipv4Addr::LOCALHOST),
                    },
                    0,
                );
            }
        }
    } else {
        let node = CStr::from_ptr(node).to_bytes();
        name = Some(node);
        if let Some((ip, zone)) = address(node) {
            if !families[usize::from(ip.is_ipv6())] {
                return EAI_ADDRFAMILY;
            }
            all.push(ip, zone);
        } else if hints.ai_flags & libc::AI_NUMERICHOST != 0 {
            return libc::EAI_NONAME;
        } else {
            let r = search(node, families, &mut all);
            if r != 0 {
                return r;
            }
            order(&mut all);
        }
    }
    let r = results(
        &all,
        &hints,
        ports,
        name.filter(|_| hints.ai_flags & libc::AI_CANONNAME != 0),
    );
    if r.is_null() {
        return libc::EAI_MEMORY;
    }
    *out = r;
    0
}

#[no_mangle]
pub unsafe extern "C" fn freeaddrinfo(mut a: *mut addrinfo) {
    while !a.is_null() {
        let next = (*a).ai_next;
        crate::malloc::free((*a).ai_canonname.cast());
        crate::malloc::free(a.cast());
        a = next;
    }
}

/// The configuration is read again for each name.
#[no_mangle]
pub extern "C" fn __res_init() -> c_int {
    0
}

/// `struct __res_state`, of which somebody might read the options.
static mut RESOLVER: [u64; 71] = [0; 71];

#[no_mangle]
pub extern "C" fn __res_state() -> *mut c_void {
    (&raw mut RESOLVER).cast()
}

#[thread_local]
static mut H_ERRNO: c_int = 0;

#[no_mangle]
pub extern "C" fn __h_errno_location() -> *mut c_int {
    &raw mut H_ERRNO
}

const _: *const c_void = null();
