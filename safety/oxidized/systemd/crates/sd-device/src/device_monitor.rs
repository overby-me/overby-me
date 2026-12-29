//! `src/libsystemd/sd-device/device-monitor.c`: uevents, from the kernel and
//! from udevd.

use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};

use indexmap::{IndexMap, IndexSet};
use sd_basic::errno::errno_is_transient;
use sd_basic::io_util::flush_fd;
use sd_basic::log::{LOG_DEBUG, log_enabled};
use sd_basic::mountpoint_util::dev_is_devtmpfs;
use sd_basic::namespace_util::network_namespace_is_init;
use sd_basic::socket_util::{Sockaddr, fd_set_rcvbuf, next_datagram_size_fd, recvmsg_safe, socket};
use sd_basic::string_util::strna;
use sd_basic::uid_range::{
    UidRange, UidRangeUsernsMode, uid_range_contains, uid_range_load_userns,
};
use sd_basic::{Errno, Result, log_debug, log_debug_errno, log_debug_errno_field};

use crate::Device;
use crate::device_filter::{MatchMap, update_match_strv};

/// The multicast group to listen to, as a mask.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum MonitorNetlinkGroup {
    /// Only messages sent directly.
    None = 0,
    Kernel = 1,
    /// What udevd sends after it has processed the kernel's event.
    Udev = 2,
}

/// Marks messages of udevd, in network byte order for the socket filter.
pub const UDEV_MONITOR_MAGIC: u32 = 0xfeed_cafe;

/// `sizeof(monitor_netlink_header)`
pub const MONITOR_NETLINK_HEADER_SIZE: usize = 40;

// `struct monitor_netlink_header`: `libudev\0`, magic, size of the header,
// offset and length of the properties, and the hashes to filter by. The magic
// and the hashes are in network byte order, the others in that of the host.
const PREFIX: &[u8; 8] = b"libudev\0";
const OFFSET_MAGIC: usize = 8;
const OFFSET_PROPERTIES_OFF: usize = 16;
const OFFSET_FILTER_SUBSYSTEM_HASH: u32 = 24;
const OFFSET_FILTER_DEVTYPE_HASH: u32 = 28;
const OFFSET_FILTER_TAG_BLOOM_HI: u32 = 32;
const OFFSET_FILTER_TAG_BLOOM_LO: u32 = 36;

const RECEIVE_BUFFER_SIZE: usize = 128 * 1024 * 1024;

/// The part of `struct sockaddr_nl` that varies.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NetlinkAddress {
    pub pid: u32,
    pub groups: u32,
}

/// A socket on which uevents arrive, `sd_device_monitor`.
///
/// The owner watches [`Self::fd`] for input after [`Self::start`], and calls
/// [`Self::receive`] then.
pub struct DeviceMonitor {
    sock: OwnedFd,
    address: NetlinkAddress,
    /// The only one allowed to send messages directly.
    trusted_sender: Option<u32>,

    mapped_userns_uid_range: Option<UidRange>,

    /// Subsystem and type.
    subsystem_filter: IndexSet<(String, Option<String>)>,
    tag_filter: IndexSet<String>,
    match_sysattr_filter: MatchMap,
    nomatch_sysattr_filter: MatchMap,
    match_parent_filter: IndexSet<String>,
    nomatch_parent_filter: IndexSet<String>,
    filter_uptodate: bool,

    running: bool,
    /// The groups to join again, while stopped.
    dropped_multicast_groups: Option<Vec<u32>>,

    description: Option<String>,
}

macro_rules! log_monitor {
    ($m:expr, $($arg:tt)+) => {
        log_debug!("sd-device-monitor({}): {}", strna($m.description.as_deref()), format_args!($($arg)+))
    };
}

macro_rules! log_monitor_errno {
    ($m:expr, $e:expr, $($arg:tt)+) => {
        log_debug_errno!($e, "sd-device-monitor({}): {}", strna($m.description.as_deref()), format_args!($($arg)+))
    };
}

macro_rules! log_device_monitor {
    ($d:expr, $m:expr, $($arg:tt)+) => {
        log_device_debug!($d, "sd-device-monitor({}): {}", strna($m.description.as_deref()), format_args!($($arg)+))
    };
}

macro_rules! log_device_monitor_errno {
    ($d:expr, $m:expr, $e:expr, $($arg:tt)+) => {
        log_device_debug_errno!(
            $d, $e, "sd-device-monitor({}): {}", strna($m.description.as_deref()), format_args!($($arg)+))
    };
}

fn sockaddr_nl(address: NetlinkAddress) -> libc::sockaddr_nl {
    // SAFETY: all zeroes is a valid address.
    let mut sa: libc::sockaddr_nl = unsafe { std::mem::zeroed() };
    sa.nl_family = libc::AF_NETLINK as libc::sa_family_t;
    sa.nl_pid = address.pid;
    sa.nl_groups = address.groups;
    sa
}

fn setsockopt<T>(fd: BorrowedFd, level: i32, option: i32, value: &T) -> Result {
    // SAFETY: the option is read from an object of the size given.
    Errno::result(unsafe {
        libc::setsockopt(
            fd.as_raw_fd(),
            level,
            option,
            (&raw const *value).cast(),
            size_of::<T>() as libc::socklen_t,
        )
    })
    .map(drop)
}

/// `netlink_socket_get_multicast_groups()`, as numbers counted from 1.
fn netlink_socket_get_multicast_groups(fd: BorrowedFd) -> Result<Vec<u32>> {
    let get = |buf: *mut libc::c_void, len: &mut libc::socklen_t| {
        // SAFETY: the kernel writes at most `len` bytes.
        Errno::result(unsafe {
            libc::getsockopt(
                fd.as_raw_fd(),
                libc::SOL_NETLINK,
                libc::NETLINK_LIST_MEMBERSHIPS,
                buf,
                len,
            )
        })
    };
    let mut len = 0;
    get(std::ptr::null_mut(), &mut len)?;
    let mut words = vec![0u32; (len as usize).div_ceil(4)];
    let old_len = len;
    if len > 0 {
        get(words.as_mut_ptr().cast(), &mut len)?;
        if old_len != len {
            return Err(Errno::EIO);
        }
    }
    Ok((0..)
        .zip(&words)
        .flat_map(|(i, word)| {
            (0..32)
                .filter(move |j| word & 1 << j != 0)
                .map(move |j| i * 32 + j + 1)
        })
        .collect())
}

/// MurmurHash2 by Austin Appleby, with seed 0.
fn string_hash32(s: &str) -> u32 {
    const M: u32 = 0x5bd1_e995;
    let mut h = s.len() as u32;
    let (chunks, rest) = s.as_bytes().as_chunks();
    for chunk in chunks {
        let mut k = u32::from_ne_bytes(*chunk).wrapping_mul(M);
        k ^= k >> 24;
        h = h.wrapping_mul(M) ^ k.wrapping_mul(M);
    }
    if !rest.is_empty() {
        for (i, b) in rest.iter().enumerate() {
            h ^= u32::from(*b) << (8 * i);
        }
        h = h.wrapping_mul(M);
    }
    h ^= h >> 13;
    h = h.wrapping_mul(M);
    h ^ h >> 15
}

/// Four bits, chosen by the hash.
fn string_bloom64(s: &str) -> u64 {
    let hash = string_hash32(s);
    [0, 6, 12, 18]
        .into_iter()
        .fold(0, |bits, shift| bits | 1 << (hash >> shift & 63))
}

/// A socket filter being put together. Too large ones are an error.
struct Filter(Vec<libc::sock_filter>);

impl Filter {
    const MAX: usize = 512;

    fn push(&mut self, code: u32, k: u32, jt: usize, jf: usize) -> Result {
        // The offsets of jumps are bytes. A larger one would lead to the wrong instruction.
        let (Ok(jt), Ok(jf)) = (jt.try_into(), jf.try_into()) else {
            return Err(Errno::E2BIG);
        };
        if self.0.len() >= Self::MAX {
            return Err(Errno::E2BIG);
        }
        self.0.push(libc::sock_filter {
            code: code as u16,
            jt,
            jf,
            k,
        });
        Ok(())
    }

    fn load(&mut self, offset: u32) -> Result {
        self.push(libc::BPF_LD | libc::BPF_W | libc::BPF_ABS, offset, 0, 0)
    }

    fn and(&mut self, mask: u32) -> Result {
        self.push(libc::BPF_ALU | libc::BPF_AND | libc::BPF_K, mask, 0, 0)
    }

    fn jump_if_equal(&mut self, value: u32, jt: usize, jf: usize) -> Result {
        self.push(libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K, value, jt, jf)
    }

    fn pass(&mut self) -> Result {
        self.push(libc::BPF_RET | libc::BPF_K, u32::MAX, 0, 0)
    }

    fn drop_packet(&mut self) -> Result {
        self.push(libc::BPF_RET | libc::BPF_K, 0, 0, 0)
    }
}

impl DeviceMonitor {
    /// For the events udevd sends.
    pub fn new() -> Result<Self> {
        Self::new_full(MonitorNetlinkGroup::Udev, None)
    }

    /// `device_monitor_new_full()`, optionally with a socket that is set up
    /// already, e.g. by socket activation.
    pub fn new_full(mut group: MonitorNetlinkGroup, fd: Option<OwnedFd>) -> Result<Self> {
        if group == MonitorNetlinkGroup::Udev
            && !std::fs::exists("/run/udev/control").unwrap_or(false)
            && dev_is_devtmpfs() != Ok(true)
        {
            // Without a udevd of our own we could only see events of the host, which are none of a
            // container's business. A socket without a group does not get any.
            log_debug!(
                "sd-device-monitor(n/a): The udev service seems not to be active, disabling the monitor."
            );
            group = MonitorNetlinkGroup::None;
        }

        let is_new = fd.is_none();
        let sock = match fd {
            Some(fd) => fd,
            None => socket(
                libc::AF_NETLINK,
                libc::SOCK_RAW | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
                libc::NETLINK_KOBJECT_UEVENT,
            )
            .map_err(|e| log_debug_errno!(e, "sd-device-monitor(n/a): Failed to create socket"))?,
        };

        let mut m = Self {
            sock,
            address: NetlinkAddress {
                pid: 0,
                groups: group as u32,
            },
            trusted_sender: None,
            mapped_userns_uid_range: None,
            subsystem_filter: IndexSet::new(),
            tag_filter: IndexSet::new(),
            match_sysattr_filter: IndexMap::new(),
            nomatch_sysattr_filter: IndexMap::new(),
            match_parent_filter: IndexSet::new(),
            nomatch_parent_filter: IndexSet::new(),
            filter_uptodate: false,
            running: false,
            dropped_multicast_groups: None,
            description: None,
        };

        if is_new {
            setsockopt(m.sock.as_fd(), libc::SOL_SOCKET, libc::SO_PASSCRED, &1i32)
                .map_err(|e| log_monitor_errno!(m, e, "Failed to set socket option SO_PASSCRED"))?;
            let sa = sockaddr_nl(m.address);
            // SAFETY: the address is valid and its size is right.
            Errno::result(unsafe {
                libc::bind(
                    m.sock.as_raw_fd(),
                    (&raw const sa).cast(),
                    size_of_val(&sa) as libc::socklen_t,
                )
            })
            .map_err(|e| log_monitor_errno!(m, e, "Failed to bind monitoring socket"))?;
        }
        m.set_nl_address()
            .map_err(|e| log_monitor_errno!(m, e, "Failed to set netlink address"))?;

        if log_enabled(LOG_DEBUG) {
            // Hardware events are only sent in the main network namespace.
            match network_namespace_is_init(Some(m.sock.as_fd())) {
                Ok(true) => {}
                Ok(false) => log_monitor!(
                    m,
                    "Netlink socket we listen on is not from the main network namespace, we won't see device events."
                ),
                Err(e) => {
                    log_monitor_errno!(
                        m,
                        e,
                        "Failed to check if we are in the main network namespace, ignoring"
                    );
                }
            }
        }

        // For socket activation the unit file says how large the buffer is.
        if is_new && let Err(e) = m.set_receive_buffer_size(RECEIVE_BUFFER_SIZE) {
            log_monitor_errno!(m, e, "Failed to increase receive buffer size, ignoring");
        }
        Ok(m)
    }

    /// Learns the address the kernel gave us, which usually is the PID.
    fn set_nl_address(&mut self) -> Result {
        let mut sa = sockaddr_nl(NetlinkAddress::default());
        let mut len = size_of_val(&sa) as libc::socklen_t;
        // SAFETY: the kernel writes at most `len` bytes.
        Errno::result(unsafe {
            libc::getsockname(self.sock.as_raw_fd(), (&raw mut sa).cast(), &raw mut len)
        })?;
        self.address.pid = sa.nl_pid;
        Ok(())
    }

    pub fn address(&self) -> NetlinkAddress {
        self.address
    }

    /// `device_monitor_allow_unicast_sender()`
    pub fn allow_unicast_sender(&mut self, sender: &Self) {
        self.trusted_sender = Some(sender.address.pid).filter(|pid| *pid != 0);
    }

    /// Like [`Self::allow_unicast_sender`], for an address known by other means.
    pub fn allow_unicast_address(&mut self, sender: NetlinkAddress) {
        self.trusted_sender = Some(sender.pid).filter(|pid| *pid != 0);
    }

    /// Returns false if that is the size already.
    pub fn set_receive_buffer_size(&self, size: usize) -> Result<bool> {
        fd_set_rcvbuf(self.sock.as_fd(), size, false)
    }

    /// To be watched for `EPOLLIN`.
    pub fn fd(&self) -> BorrowedFd<'_> {
        self.sock.as_fd()
    }

    pub fn is_running(&self) -> bool {
        self.running
    }

    pub fn set_description(&mut self, description: Option<&str>) {
        self.description = description.map(str::to_owned);
    }

    pub fn description(&self) -> Option<&str> {
        self.description.as_deref()
    }

    fn update_multicast_groups(&self, groups: &[u32], add: bool) -> Result {
        let option = if add {
            libc::NETLINK_ADD_MEMBERSHIP
        } else {
            libc::NETLINK_DROP_MEMBERSHIP
        };
        groups
            .iter()
            .try_for_each(|group| setsockopt(self.sock.as_fd(), libc::SOL_NETLINK, option, group))
    }

    /// Leaves the multicast groups, so that nothing piles up. The owner stops
    /// watching the descriptor.
    pub fn stop(&mut self) -> Result {
        if self.dropped_multicast_groups.is_none() {
            let groups = netlink_socket_get_multicast_groups(self.sock.as_fd())?;
            self.update_multicast_groups(&groups, false)?;
            self.dropped_multicast_groups = Some(groups);
        }
        self.running = false;
        Ok(())
    }

    /// Installs the filter. After a stop, drops what arrived meanwhile, and
    /// joins the multicast groups again.
    pub fn start(&mut self) -> Result {
        self.filter_update()
            .map_err(|e| log_monitor_errno!(self, e, "Failed to update filter"))?;
        if let Some(groups) = self.dropped_multicast_groups.take() {
            flush_fd(self.sock.as_fd())?;
            self.update_multicast_groups(&groups, true)
                .inspect_err(|_| self.dropped_multicast_groups = Some(groups))?;
        }
        self.running = true;
        Ok(())
    }

    fn check_subsystem_filter(&self, device: &Device) -> Result<bool> {
        for (subsystem, devtype) in &self.subsystem_filter {
            if device.is_subsystem_devtype(Some(subsystem), devtype.as_deref())? {
                return Ok(true);
            }
        }
        Ok(self.subsystem_filter.is_empty())
    }

    fn passes_filter(&self, device: &Device) -> Result<bool> {
        Ok(self.check_subsystem_filter(device)?
            && (self.tag_filter.is_empty()
                || self.tag_filter.iter().any(|tag| device.has_tag(tag)))
            && device.match_sysattr(&self.match_sysattr_filter, &self.nomatch_sysattr_filter)
            && device.match_parent(&self.match_parent_filter, &self.nomatch_parent_filter))
    }

    fn check_sender_uid(&mut self, uid: libc::uid_t) -> bool {
        // Of the same user, which only happens for messages sent directly.
        let own = [nix::unistd::getuid(), nix::unistd::geteuid()];
        if uid == 0 || own.iter().any(|u| u.as_raw() == uid) {
            return true;
        }
        if self.mapped_userns_uid_range.is_none() {
            match uid_range_load_userns(None, UidRangeUsernsMode::UidInside) {
                Ok(range) => self.mapped_userns_uid_range = Some(range),
                Err(e) => {
                    log_monitor_errno!(
                        self,
                        e,
                        "Failed to load UID ranges mapped to the current user namespace, ignoring"
                    );
                }
            }
        }
        // A user that is not part of our namespace is outside of it.
        !self
            .mapped_userns_uid_range
            .as_ref()
            .is_some_and(|range| uid_range_contains(range, uid))
    }

    /// The next device something happened to. `None` if it does not pass the
    /// filter. `EAGAIN` if there is no message, or one to be ignored.
    pub fn receive(&mut self) -> Result<Option<Device>> {
        let log_unless_transient = |e| {
            if !errno_is_transient(e) {
                log_monitor_errno!(self, e, "Failed to get the received message size");
            }
            e
        };
        let size = next_datagram_size_fd(self.sock.as_fd()).map_err(log_unless_transient)?;
        let mut buf = vec![0; size];
        // SAFETY: plain computation.
        let control_size = unsafe { libc::CMSG_SPACE(size_of::<libc::ucred>() as u32) } as usize;
        let message =
            recvmsg_safe(self.sock.as_fd(), &mut buf, control_size, 0).inspect_err(|e| {
                if !errno_is_transient(*e) {
                    let reason = match e {
                        Errno::ECHRNG => "got truncated control data".to_owned(),
                        Errno::EXFULL => "got truncated payload data".to_owned(),
                        e => sd_basic::errno::strerror(*e),
                    };
                    log_debug_errno_field!(
                        *e,
                        "sd-device-monitor({}): Failed to receive message: {reason}",
                        strna(self.description.as_deref())
                    );
                }
            })?;
        let buf = &buf[..message.size];
        if buf.len() < 32 {
            log_monitor!(
                self,
                "Invalid message length ({}), ignoring message.",
                buf.len()
            );
            return Err(Errno::EINVAL);
        }

        let Some(Sockaddr::Netlink { pid, groups }) = message.sender else {
            log_monitor!(self, "Message without a netlink address ignored.");
            return Err(Errno::EAGAIN);
        };
        if groups == MonitorNetlinkGroup::None as u32 {
            if self.trusted_sender != Some(pid) {
                log_monitor!(self, "Unicast netlink message ignored.");
                return Err(Errno::EAGAIN);
            }
        } else if groups == MonitorNetlinkGroup::Kernel as u32 && pid > 0 {
            log_monitor!(
                self,
                "Multicast kernel netlink message from PID {pid} ignored."
            );
            return Err(Errno::EAGAIN);
        }

        let Some(cred) = message.ucred() else {
            log_monitor!(self, "No sender credentials received, ignoring message.");
            return Err(Errno::EAGAIN);
        };
        if !self.check_sender_uid(cred.uid) {
            log_monitor!(self, "Sender uid={}, message ignored.", cred.uid);
            return Err(Errno::EAGAIN);
        }

        let Some(nul) = buf.iter().position(|b| *b == 0) else {
            log_monitor!(self, "Received message without NUL, ignoring message.");
            return Err(Errno::EAGAIN);
        };
        let from_udev = buf.starts_with(PREFIX);
        let offset = if from_udev {
            let u32_at =
                |at: usize| u32::from_ne_bytes([buf[at], buf[at + 1], buf[at + 2], buf[at + 3]]);
            let (magic, expected) = (u32_at(OFFSET_MAGIC), UDEV_MONITOR_MAGIC.to_be());
            if magic != expected {
                log_monitor!(
                    self,
                    "Invalid message signature ({magic:x} != {expected:x})."
                );
                return Err(Errno::EAGAIN);
            }
            let offset = u32_at(OFFSET_PROPERTIES_OFF);
            if offset as usize > buf.len() - 32 {
                log_monitor!(
                    self,
                    "Invalid properties offset ({offset}) for message of length {}.",
                    buf.len()
                );
                return Err(Errno::EAGAIN);
            }
            offset as usize
        } else {
            // The kernel starts with ACTION@DEVPATH.
            if !buf[..nul].windows(2).any(|w| w == b"@/") {
                log_monitor!(self, "Invalid message header.");
                return Err(Errno::EAGAIN);
            }
            if nul + 1 >= buf.len() {
                log_monitor!(self, "Invalid message length.");
                return Err(Errno::EAGAIN);
            }
            nul + 1
        };

        let device = Device::new_from_nulstr(&buf[offset..]).map_err(|e| {
            log_monitor_errno!(self, e, "Failed to create device from received message")
        })?;
        if from_udev {
            device.set_is_initialized();
        }

        let passes = self.passes_filter(&device).map_err(|e| {
            log_device_monitor_errno!(
                &device,
                self,
                e,
                "Failed to check received device passing filter"
            )
        })?;
        if !passes {
            log_device_monitor!(
                &device,
                self,
                "Received device does not pass filter, ignoring."
            );
            return Ok(None);
        }
        Ok(Some(device))
    }

    /// `device_monitor_send()`: to everybody listening for events of udevd, or
    /// to one only.
    pub fn send(&self, destination: Option<NetlinkAddress>, device: &Device) -> Result<usize> {
        let properties = device.properties_nulstr();
        if properties.len() < 32 {
            log_device_monitor!(
                device,
                self,
                "Length of device property nulstr is too small to contain valid device information."
            );
            return Err(Errno::EINVAL);
        }
        let subsystem = device.subsystem().map_err(|e| {
            log_device_monitor_errno!(device, self, e, "Failed to get device subsystem")
        })?;
        let devtype_hash = device.devtype().map_or(0, |t| string_hash32(&t));
        let bloom = device
            .tags()
            .iter()
            .fold(0, |bits, tag| bits | string_bloom64(tag));

        let mut message = Vec::with_capacity(MONITOR_NETLINK_HEADER_SIZE + properties.len());
        message.extend(PREFIX);
        message.extend(UDEV_MONITOR_MAGIC.to_be_bytes());
        message.extend((MONITOR_NETLINK_HEADER_SIZE as u32).to_ne_bytes());
        message.extend((MONITOR_NETLINK_HEADER_SIZE as u32).to_ne_bytes());
        message.extend((properties.len() as u32).to_ne_bytes());
        message.extend(string_hash32(&subsystem).to_be_bytes());
        message.extend(devtype_hash.to_be_bytes());
        message.extend(((bloom >> 32) as u32).to_be_bytes());
        message.extend((bloom as u32).to_be_bytes());
        message.extend(properties);

        let sa = sockaddr_nl(destination.unwrap_or(NetlinkAddress {
            pid: 0,
            groups: MonitorNetlinkGroup::Udev as u32,
        }));
        // SAFETY: message and address are valid and of the sizes given.
        let n = Errno::result(unsafe {
            libc::sendto(
                self.sock.as_raw_fd(),
                message.as_ptr().cast(),
                message.len(),
                0,
                (&raw const sa).cast(),
                size_of_val(&sa) as libc::socklen_t,
            )
        });
        match n {
            // That is what happens if nobody listens.
            Err(Errno::ECONNREFUSED) if destination.is_none() => {
                log_device_monitor!(device, self, "Passed to netlink monitor.");
                Ok(0)
            }
            Err(e) => Err(log_device_monitor_errno!(
                device,
                self,
                e,
                "Failed to send device to netlink monitor"
            )),
            Ok(n) => {
                log_device_monitor!(device, self, "Passed {n} byte to netlink monitor.");
                Ok(n as usize)
            }
        }
    }

    /// Lets the kernel do most of the filtering. [`Self::start`] calls this.
    pub fn filter_update(&mut self) -> Result {
        if self.filter_uptodate {
            return Ok(());
        }
        if self.address.groups == MonitorNetlinkGroup::Kernel as u32
            || (self.subsystem_filter.is_empty() && self.tag_filter.is_empty())
        {
            self.filter_uptodate = true;
            return Ok(());
        }

        let mut f = Filter(Vec::new());
        // What is not from udevd passes, so that we can complain about it.
        f.load(OFFSET_MAGIC as u32)?;
        f.jump_if_equal(UDEV_MONITOR_MAGIC, 1, 0)?;
        f.pass()?;

        if !self.tag_filter.is_empty() {
            let mut tag_matches = self.tag_filter.len();
            for tag in &self.tag_filter {
                let bits = string_bloom64(tag);
                let (hi, lo) = ((bits >> 32) as u32, bits as u32);
                f.load(OFFSET_FILTER_TAG_BLOOM_HI)?;
                f.and(hi)?;
                // On to the next tag if it does not match.
                f.jump_if_equal(hi, 0, 3)?;
                f.load(OFFSET_FILTER_TAG_BLOOM_LO)?;
                f.and(lo)?;
                // Past all other tags if it does, each of which takes 6 instructions.
                tag_matches -= 1;
                f.jump_if_equal(lo, 1 + tag_matches * 6, 0)?;
            }
            f.drop_packet()?;
        }

        if !self.subsystem_filter.is_empty() {
            for (subsystem, devtype) in &self.subsystem_filter {
                f.load(OFFSET_FILTER_SUBSYSTEM_HASH)?;
                match devtype {
                    None => f.jump_if_equal(string_hash32(subsystem), 0, 1)?,
                    Some(devtype) => {
                        f.jump_if_equal(string_hash32(subsystem), 0, 3)?;
                        f.load(OFFSET_FILTER_DEVTYPE_HASH)?;
                        f.jump_if_equal(string_hash32(devtype), 0, 1)?;
                    }
                }
                f.pass()?;
            }
            f.drop_packet()?;
        }
        f.pass()?;

        // SAFETY: all zeroes is a valid filter. Its padding is passed to the kernel as well, and valgrind looks at it.
        let mut filter: libc::sock_fprog = unsafe { std::mem::zeroed() };
        filter.len = f.0.len() as u16;
        filter.filter = f.0.as_mut_ptr();
        setsockopt(
            self.sock.as_fd(),
            libc::SOL_SOCKET,
            libc::SO_ATTACH_FILTER,
            &filter,
        )?;
        self.filter_uptodate = true;
        Ok(())
    }

    /// Like the following ones, returns whether that is a new condition. One
    /// of each kind has to be met.
    pub fn filter_add_match_subsystem_devtype(
        &mut self,
        subsystem: &str,
        devtype: Option<&str>,
    ) -> bool {
        let is_new = self
            .subsystem_filter
            .insert((subsystem.to_owned(), devtype.map(str::to_owned)));
        self.filter_uptodate &= !is_new;
        is_new
    }

    pub fn filter_add_match_tag(&mut self, tag: &str) -> bool {
        let is_new = self.tag_filter.insert(tag.to_owned());
        self.filter_uptodate &= !is_new;
        is_new
    }

    /// All attributes with `match_` have to match, and none of the others.
    pub fn filter_add_match_sysattr(
        &mut self,
        sysattr: &str,
        value: Option<&str>,
        match_: bool,
    ) -> bool {
        let map = if match_ {
            &mut self.match_sysattr_filter
        } else {
            &mut self.nomatch_sysattr_filter
        };
        update_match_strv(map, sysattr, value, true)
    }

    pub fn filter_add_match_parent(&mut self, device: &Device, match_: bool) -> bool {
        let set = if match_ {
            &mut self.match_parent_filter
        } else {
            &mut self.nomatch_parent_filter
        };
        set.insert(device.syspath())
    }

    pub fn filter_remove(&mut self) -> Result {
        self.subsystem_filter.clear();
        self.tag_filter.clear();
        self.match_sysattr_filter.clear();
        self.nomatch_sysattr_filter.clear();
        self.match_parent_filter.clear();
        self.nomatch_parent_filter.clear();
        setsockopt(
            self.sock.as_fd(),
            libc::SOL_SOCKET,
            libc::SO_DETACH_FILTER,
            &0i32,
        )?;
        self.filter_uptodate = true;
        Ok(())
    }
}
