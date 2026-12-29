//! `src/timesync/timesyncd-manager.c`: asking one server after the other for the time, and setting the clock.

use std::net::IpAddr;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::rc::Rc;

use sd_basic::clock_util::{TIME_EPOCH, TIMESYNCD_CLOCK_FILE};
use sd_basic::errno::{errno_is_transient, strerror};
use sd_basic::fs_util::{touch, touch_file};
use sd_basic::in_addr_util::in6_addr_is_link_local;
use sd_basic::log::{LOG_DEBUG, LOG_INFO};
use sd_basic::random_util::random_bytes;
use sd_basic::sd_daemon::sd_notify;
use sd_basic::sd_messages::SD_MESSAGE_TIME_SYNC;
use sd_basic::socket_address::{
    Sockaddr, bind, setsockopt_int, sockaddr_equal, socket_ipv6_is_enabled,
};
use sd_basic::socket_util::{cmsg_space, recvmsg_safe, socket_set_option};
use sd_basic::stat_util::MODE_INVALID;
use sd_basic::time::{
    RateLimit, TimestampStyle, TripleTimestamp, USEC_INFINITY, USEC_PER_SEC, Usec,
    format_timestamp_style, now, time_change_fd,
};
use sd_basic::user_util::{GID_INVALID, UID_INVALID};
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_error, log_error_errno, log_full, log_info,
    log_struct, log_warning, log_warning_errno, log_warning_errno_field,
};
use sd_daemon_shared::bus_event::bus_emit_properties_changed;
use sd_daemon_shared::daemon::set_signal_exit;
use sd_daemon_shared::event_source::{add_memory_pressure, add_sigrtmin18};
use sd_daemon_shared::sd_resolve::{ResolveHints, ResolveReply, gai_strerror, resolve_getaddrinfo};
use sd_daemon_shared::{AttachedClient, Daemon, application};
use sd_event::{Enabled, Fired, SourceId};
use sd_shared::network_util::network_is_online;
use sd_shared::sd_network::{NetworkMonitor, sd_network_get_ntp};
use sd_varlink::json::{
    self, Builder, DispatchField, DispatchFlags, MANDATORY, Value, VariantType,
};
use sd_varlink::{Reply, Varlink, dispatch_table};

use crate::timesyncd_ntp_message::{
    NTP_LEAP_MINUSSEC, NTP_LEAP_NOTINSYNC, NTP_LEAP_PLUSSEC, NTP_MODE_CLIENT, NTP_MODE_SERVER,
    NTP_MSG_SIZE, NtpMsg, NtpTs, OFFSET_1900_1970, ntp_field,
};
use crate::timesyncd_server::{
    ServerId, ServerName, ServerType, server_address_pretty, server_name_flush_addresses,
    server_name_free, server_name_new,
};
use sd_shared::dns_domain::dns_name_is_valid_or_address;

/// Expected accuracy, which the poll interval depends on.
const NTP_ACCURACY_SEC: f64 = 0.2;

/// The clock is slewed up to this difference, and jumps if it is larger. The limit of the kernel is 0.5s.
const NTP_MAX_ADJUST: f64 = 0.4;

const NTP_ROOT_DISTANCE_MAX_USEC: Usec = 5 * USEC_PER_SEC;

/// Then another server is tried.
const NTP_MAX_MISSED_REPLIES: u32 = 2;

const RATELIMIT_INTERVAL_USEC: Usec = 10 * USEC_PER_SEC;
const RATELIMIT_BURST: u32 = 10;

const TIMEOUT_USEC: Usec = 10 * USEC_PER_SEC;

/// RFC 4330: "A client MUST NOT under any conditions use a poll interval less than 15 seconds."
pub const NTP_POLL_INTERVAL_MIN_USEC: Usec = 32 * USEC_PER_SEC;
pub const NTP_POLL_INTERVAL_MAX_USEC: Usec = 2048 * USEC_PER_SEC;

const NTP_RETRY_INTERVAL_MIN_USEC: Usec = 15 * USEC_PER_SEC;
const NTP_RETRY_INTERVAL_MAX_USEC: Usec = 6 * 60 * USEC_PER_SEC;

pub const DEFAULT_CONNECTION_RETRY_USEC: Usec = 30 * USEC_PER_SEC;
const DEFAULT_SAVE_TIME_INTERVAL_USEC: Usec = 60 * USEC_PER_SEC;

const SYNCHRONIZED_FILE: &str = "/run/systemd/timesync/synchronized";

/// In seconds.
#[derive(Clone, Copy, Debug, Default)]
struct Sample {
    offset: f64,
    delay: f64,
}

const N_SAMPLES: usize = 8;

pub struct Manager {
    pub daemon: Daemon<Manager>,

    /// By [`ServerType`].
    pub servers: [Vec<ServerName>; ServerType::COUNT],
    pub last_server_id: u64,
    ratelimit: RateLimit,
    pub exhausted_servers: bool,
    pub fallback_set: bool,

    network_monitor: Option<NetworkMonitor>,

    // Peer
    resolve_query: Option<SourceId>,
    resolve_varlink: Option<AttachedClient>,
    event_receive: Option<SourceId>,
    pub current_server_name: Option<ServerId>,
    /// An index into the addresses of that one.
    current_server_address: Option<usize>,
    /// Belongs to `event_receive`.
    server_socket: Option<Rc<OwnedFd>>,
    missed_replies: u32,
    pub packet_count: u64,
    event_timeout: Option<SourceId>,
    talking: bool,

    // The last request
    trans_time: libc::timespec,
    request_nonce: NtpTs,
    retry_interval: Usec,
    pub connection_retry_usec: Usec,
    pending: bool,

    // When to ask again
    event_timer: Option<SourceId>,
    pub poll_interval_usec: Usec,
    pub poll_interval_min_usec: Usec,
    pub poll_interval_max_usec: Usec,
    poll_resync: bool,

    samples: [Sample; N_SAMPLES],
    samples_idx: usize,
    pub samples_jitter: f64,
    pub root_distance_max_usec: Usec,

    /// Whether the next change of the clock is our own.
    jumped: bool,
    pub drift_freq: i64,
    event_clock_watch: Option<SourceId>,

    event_retry: Option<SourceId>,

    /// The hardware clock is not touched then.
    pub rtc_local_time: bool,

    // The last response
    pub ntpmsg: NtpMsg,
    pub origin_time: libc::timespec,
    pub dest_time: libc::timespec,
    pub spike: bool,

    /// Whether the clock was ever set.
    synchronized: bool,

    event_save_time: Option<SourceId>,
    pub save_time_interval_usec: Usec,

    /// Announces changes of several lists at once.
    deferred_ntp_server_event_source: Option<SourceId>,
    ntp_server_changed: [bool; ServerType::COUNT],
}

application!(Manager, daemon);

pub fn timespec_to_usec(ts: &libc::timespec) -> Usec {
    ts.tv_sec as Usec * USEC_PER_SEC + ts.tv_nsec as Usec / 1000
}

#[expect(clippy::cast_precision_loss, reason = "the same arithmetic as in C")]
fn ts_to_d(ts: &libc::timespec) -> f64 {
    ts.tv_sec as f64 + 1.0e-9 * ts.tv_nsec as f64
}

const ZERO_TIMESPEC: libc::timespec = libc::timespec {
    tv_sec: 0,
    tv_nsec: 0,
};

impl Manager {
    fn server(&self, n: ServerId) -> Option<&ServerName> {
        self.servers[n.type_ as usize].iter().find(|s| s.id == n.id)
    }

    pub fn server_mut(&mut self, n: ServerId) -> Option<&mut ServerName> {
        self.servers[n.type_ as usize]
            .iter_mut()
            .find(|s| s.id == n.id)
    }

    pub fn current_server(&self) -> Option<&ServerName> {
        self.server(self.current_server_name?)
    }

    pub fn current_address(&self) -> Option<&Sockaddr> {
        self.current_server()?
            .addresses
            .get(self.current_server_address?)
    }

    /// Address and name, for messages.
    fn current_pretty(&self) -> String {
        let address = self
            .current_address()
            .map_or_else(|| "n/a".into(), server_address_pretty);
        format!(
            "{address} ({})",
            self.current_server().map_or("n/a", |n| n.string.as_str())
        )
    }

    fn current_name(&self) -> String {
        self.current_server()
            .map_or_else(|| "n/a".into(), |n| n.string.clone())
    }
}

// Requests

fn manager_timeout(m: &mut Manager) -> Result {
    log_info!("Timed out waiting for reply from {}.", m.current_pretty());
    manager_connect(m)
}

fn sendto(fd: BorrowedFd<'_>, data: &[u8], address: &Sockaddr) -> Result<usize> {
    let sa = address.to_raw();
    // SAFETY: buffer and address are as large as said.
    let n = unsafe {
        libc::sendto(
            fd.as_raw_fd(),
            data.as_ptr().cast(),
            data.len(),
            libc::MSG_DONTWAIT,
            sa.as_ptr(),
            sa.len(),
        )
    };
    Errno::result(n).map(|n| n as usize)
}

fn realtime_now() -> libc::timespec {
    let mut ts = ZERO_TIMESPEC;
    // SAFETY: the clock always exists.
    unsafe { libc::clock_gettime(libc::CLOCK_REALTIME, &raw mut ts) };
    ts
}

fn manager_send_request(m: &mut Manager) -> Result {
    m.daemon.event.drop_source(&mut m.event_timeout);

    let (fd, address) = match (manager_listen_setup(m), m.current_address()) {
        (Ok(fd), Some(address)) => (fd, address.clone()),
        (Ok(_), None) => return Err(Errno::EHOSTUNREACH),
        (Err(e), _) => {
            log_warning_errno!(e, "Failed to set up connection socket");
            return manager_connect(m);
        }
    };

    // The server sends the transmit timestamp back. A random one says nothing about our clock, and nobody who cannot see
    // the packet is able to answer it.
    let mut nonce = [0u8; 8];
    random_bytes(&mut nonce);
    m.request_nonce = NtpTs::from_ne_bytes(nonce);
    let request = NtpMsg {
        field: ntp_field(0, 4, NTP_MODE_CLIENT),
        trans_time: m.request_nonce,
        ..Default::default()
    }
    .to_bytes();
    let pretty = m.current_pretty();

    m.trans_time = realtime_now();
    match sendto(fd.as_fd(), &request, &address) {
        Ok(NTP_MSG_SIZE) => {
            m.pending = true;
            log_debug!("Sent NTP request to {pretty}.");
        }
        r => {
            log_debug_errno!(
                r.err().unwrap_or(Errno::EIO),
                "Sending NTP request to {pretty} failed"
            );
            return manager_connect(m);
        }
    }

    // With more and more time in between, in case that the packets never arrive.
    m.retry_interval = if m.retry_interval == 0 {
        NTP_RETRY_INTERVAL_MIN_USEC
    } else {
        (m.retry_interval * 4 / 3).min(NTP_RETRY_INTERVAL_MAX_USEC)
    };
    manager_arm_timer(m, m.retry_interval)
        .map_err(|e| log_error_errno!(e, "Failed to rearm timer"))?;

    m.missed_replies += 1;
    if m.missed_replies > NTP_MAX_MISSED_REPLIES {
        let at = now(libc::CLOCK_BOOTTIME) + TIMEOUT_USEC;
        let source = m
            .daemon
            .event
            .add_time(
                libc::CLOCK_BOOTTIME,
                at,
                0,
                Rc::new(|m, _, _| manager_timeout(m)),
            )
            .map_err(|e| log_error_errno!(e, "Failed to arm timeout timer"))?;
        m.event_timeout = Some(source);
    }
    Ok(())
}

fn manager_arm_timer(m: &mut Manager, next: Usec) -> Result {
    if let Some(timer) = m.event_timer {
        m.daemon.event.set_time_relative(timer, next)?;
        return m.daemon.event.set_enabled(timer, Enabled::OneShot);
    }
    let handler = Rc::new(|m: &mut Manager, _, _| manager_send_request(m));
    m.event_timer = Some(m.daemon.event.add_time_relative(
        libc::CLOCK_BOOTTIME,
        next,
        0,
        handler,
    )?);
    Ok(())
}

// The clock

fn manager_clock_watch(m: &mut Manager) -> Result {
    let _ = manager_clock_watch_setup(m);
    if std::mem::take(&mut m.jumped) {
        return Ok(());
    }
    log_debug!("System time changed. Resyncing.");
    m.poll_resync = true;
    manager_send_request(m)
}

/// Wakes us up when somebody else sets the clock.
fn manager_clock_watch_setup(m: &mut Manager) -> Result {
    m.daemon.event.drop_source(&mut m.event_clock_watch);
    let source = time_change_fd()
        .and_then(|fd| {
            let handler = Rc::new(|m: &mut Manager, _, _| manager_clock_watch(m));
            m.daemon
                .event
                .add_io_owned(fd, libc::EPOLLIN as u32, handler)
        })
        .map_err(|e| log_error_errno!(e, "Failed to create clock watch event source"))?;
    m.event_clock_watch = Some(source);
    Ok(())
}

#[expect(clippy::cast_precision_loss, reason = "the same arithmetic as in C")]
fn manager_adjust_clock(m: &mut Manager, offset: f64, leap_sec: i32) -> Result {
    // SAFETY: all zeros is a valid value.
    let mut tmx: libc::timex = unsafe { std::mem::zeroed() };
    let modes = libc::ADJ_STATUS | libc::ADJ_NANO | libc::ADJ_MAXERROR | libc::ADJ_ESTERROR;
    if offset.abs() < NTP_MAX_ADJUST {
        tmx.modes = modes | libc::ADJ_OFFSET | libc::ADJ_TIMECONST;
        tmx.status = libc::STA_PLL;
        tmx.offset = (offset * 1e9) as _;
        tmx.constant = libc::c_long::from((m.poll_interval_usec / USEC_PER_SEC).ilog2()) - 4;
        log_debug!("  adjust (slew): {offset:+.3} sec");
    } else {
        tmx.modes = modes | libc::ADJ_SETOFFSET;
        // With ADJ_NANO these are nanoseconds. The kernel wants -0.3s to be -1s and 700000000ns.
        tmx.time.tv_sec = offset.trunc() as _;
        tmx.time.tv_usec = (offset.fract() * 1e9) as _;
        if tmx.time.tv_usec < 0 {
            tmx.time.tv_sec -= 1;
            tmx.time.tv_usec += 1_000_000_000;
        }
        m.jumped = true;
        log_debug!("  adjust (jump): {offset:+.3} sec");
    }

    // Without this flag the kernel copies the time to the hardware clock every 11 minutes. If that runs in local time,
    // nobody can do this right, given daylight saving time and devices that travel.
    if m.rtc_local_time {
        tmx.status |= libc::STA_UNSYNC;
    }
    match leap_sec {
        1 => tmx.status |= libc::STA_INS,
        -1 => tmx.status |= libc::STA_DEL,
        _ => (),
    }

    // SAFETY: the structure is valid, and changed by the kernel.
    Errno::result(unsafe { libc::clock_adjtime(libc::CLOCK_REALTIME, &raw mut tmx) })?;

    m.drift_freq = tmx.freq;
    log_debug!(
        "  status       : {:04} {}\n  time now     : {}.{:03}\n  constant     : {}\n  offset       : {:+.3} sec\n  \
         freq offset  : {:+} ({:+} ppm)\n",
        tmx.status,
        if tmx.status & libc::STA_UNSYNC != 0 {
            "unsync"
        } else {
            "sync"
        },
        tmx.time.tv_sec,
        tmx.time.tv_usec / 1_000_000,
        tmx.constant,
        tmx.offset as f64 / 1e9,
        tmx.freq,
        tmx.freq / 65536
    );
    Ok(())
}

/// Whether the response is better ignored, as others from the same server say something else.
#[expect(clippy::cast_precision_loss, reason = "the same arithmetic as in C")]
fn manager_sample_spike_detection(m: &mut Manager, offset: f64, delay: f64) -> bool {
    m.packet_count += 1;
    if m.packet_count == 1 {
        return false;
    }

    let idx_cur = m.samples_idx;
    let idx_new = (idx_cur + 1) % N_SAMPLES;
    m.samples_idx = idx_new;
    m.samples[idx_new] = Sample { offset, delay };

    // The root mean square of the differences to the sample with the lowest delay.
    let jitter = m.samples_jitter;
    let mut idx_min = idx_cur;
    for i in 0..N_SAMPLES {
        if m.samples[i].delay > 0.0 && m.samples[i].delay < m.samples[idx_min].delay {
            idx_min = i;
        }
    }
    let min = m.samples[idx_min];
    let j: f64 = m
        .samples
        .iter()
        .map(|s| (s.offset - min.offset).powi(2))
        .sum();
    m.samples_jitter = (j / (N_SAMPLES - 1) as f64).sqrt();

    if m.poll_resync {
        return false;
    }
    // Further off than the packets were under way
    if offset.abs() > delay {
        return false;
    }
    // Too few to compare with
    if m.packet_count < 4 {
        return false;
    }
    // Nothing that is worse than the maximum error of the best one
    if offset.abs() > min.delay {
        return true;
    }
    (offset - m.samples[idx_cur].offset).abs() > 3.0 * jitter
}

fn manager_adjust_poll(m: &mut Manager, offset: f64, spike: bool) {
    let offset = offset.abs();
    if m.poll_resync {
        m.poll_interval_usec = m.poll_interval_min_usec;
        m.poll_resync = false;
    } else if !spike && offset > NTP_ACCURACY_SEC {
        m.poll_interval_usec = m.poll_interval_min_usec;
    } else if offset < NTP_ACCURACY_SEC * 0.25 {
        if m.poll_interval_usec < m.poll_interval_max_usec {
            m.poll_interval_usec *= 2;
        }
    } else if (spike || offset > NTP_ACCURACY_SEC * 0.75)
        && m.poll_interval_usec > m.poll_interval_min_usec
    {
        m.poll_interval_usec /= 2;
    }
}

// Responses

/// Why the server is of no use, if it is not.
#[expect(clippy::cast_precision_loss, reason = "the same arithmetic as in C")]
fn check_response(
    m: &Manager,
    ntpmsg: &NtpMsg,
    root_distance: f64,
) -> std::result::Result<(), (i32, String)> {
    let epoch = TIME_EPOCH + OFFSET_1900_1970;
    let debug = |s: String| Err((LOG_DEBUG, s));
    if u64::from(ntpmsg.recv_time.sec) < epoch || u64::from(ntpmsg.trans_time.sec) < epoch {
        return debug("Invalid reply, returned times before epoch. Ignoring.".into());
    }
    if ntpmsg.leap() == NTP_LEAP_NOTINSYNC || !(1..16).contains(&ntpmsg.stratum) {
        return debug("Server is not synchronized. Disconnecting.".into());
    }
    if !matches!(ntpmsg.version(), 3 | 4) {
        return debug(format!("Response NTPv{}. Disconnecting.", ntpmsg.version()));
    }
    if ntpmsg.mode() != NTP_MODE_SERVER {
        return debug(format!(
            "Unsupported mode {}. Disconnecting.",
            ntpmsg.mode()
        ));
    }
    if root_distance > m.root_distance_max_usec as f64 / USEC_PER_SEC as f64 {
        return Err((
            LOG_INFO,
            "Server has too large root distance. Disconnecting.".into(),
        ));
    }
    Ok(())
}

#[expect(clippy::cast_precision_loss, reason = "the same arithmetic as in C")]
#[expect(
    clippy::too_many_lines,
    reason = "the checks of a reply depend on their order, as in C"
)]
fn manager_receive_response(m: &mut Manager, fd: BorrowedFd<'_>, revents: u32) -> Result {
    if revents & (libc::EPOLLHUP | libc::EPOLLERR) as u32 != 0 {
        log_warning!("Server connection returned error.");
        return manager_connect(m);
    }

    let mut buffer = [0u8; NTP_MSG_SIZE];
    let control = cmsg_space(size_of::<libc::timespec>());
    let message = match recvmsg_safe(fd, &mut buffer, control, libc::MSG_DONTWAIT) {
        Ok(message) => message,
        Err(e) if errno_is_transient(e) => return Ok(()),
        Err(e) => {
            let what = match e {
                Errno::ECHRNG => "got truncated control data".into(),
                Errno::EXFULL => "got truncated payload data".into(),
                e => strerror(e),
            };
            log_warning_errno_field!(e, "Error receiving message, disconnecting: {what}");
            return manager_connect(m);
        }
    };
    if message.size < NTP_MSG_SIZE {
        log_warning!("Invalid response from server. Disconnecting.");
        return manager_connect(m);
    }
    let ntpmsg = NtpMsg::from_bytes(&buffer);

    let expected = m
        .current_address()
        .zip(message.sender.as_ref())
        .is_some_and(|(a, b)| sockaddr_equal(a, b));
    if !expected {
        log_debug!("Response from unknown server.");
        return Ok(());
    }

    let recv_time = message
        .find(libc::SOL_SOCKET, libc::SCM_TIMESTAMPNS)
        .and_then(|b| <[u8; 16]>::try_from(b).ok())
        .map(|b| {
            let half = |i: usize| i64::from_ne_bytes(std::array::from_fn(|j| b[8 * i + j]));
            libc::timespec {
                tv_sec: half(0),
                tv_nsec: half(1),
            }
        })
        .ok_or_else(|| {
            log_error!("Packet timestamp missing.");
            Errno::EINVAL
        })?;

    if !m.pending {
        log_debug!("Unexpected reply. Ignoring.");
        return Ok(());
    }
    m.missed_replies = 0;
    if ntpmsg.origin_time != m.request_nonce {
        log_debug!("Invalid reply; not our transmit time. Ignoring.");
        return Ok(());
    }

    m.daemon.event.drop_source(&mut m.event_timeout);
    let root_distance = ntpmsg.root_delay.to_d() / 2.0 + ntpmsg.root_dispersion.to_d();
    if let Err((level, reason)) = check_response(m, &ntpmsg, root_distance) {
        log_full!(level, "{reason}");
        return manager_connect(m);
    }

    m.pending = false;
    m.retry_interval = 0;
    manager_listen_stop(m);

    let leap_sec = if ntpmsg.leap() & NTP_LEAP_PLUSSEC != 0 {
        1
    } else if ntpmsg.leap() & NTP_LEAP_MINUSSEC != 0 {
        -1
    } else {
        0
    };

    // RFC 4330: with T1 to T4 the times of request sent, request received, reply sent and reply received, the delay is
    // (T4 - T1) - (T3 - T2), and the offset ((T2 - T1) + (T3 - T4)) / 2.
    let epoch = OFFSET_1900_1970 as f64;
    let origin = ts_to_d(&m.trans_time) + epoch;
    let receive = ntpmsg.recv_time.to_d();
    let trans = ntpmsg.trans_time.to_d();
    let dest = ts_to_d(&recv_time) + epoch;
    let offset = ((receive - origin) + (trans - dest)) / 2.0;
    let delay = (dest - origin) - (trans - receive);

    let spike = manager_sample_spike_detection(m, offset, delay);
    manager_adjust_poll(m, offset, spike);

    log_debug!(
        "NTP response:\n  leap         : {}\n  version      : {}\n  mode         : {}\n  stratum      : {}\n  \
         precision    : {:.6} sec ({})\n  root distance: {:.6} sec\n  reference    : {}\n  origin       : {:.3}\n  \
         receive      : {:.3}\n  transmit     : {:.3}\n  dest         : {:.3}\n  offset       : {:+.3} sec\n  \
         delay        : {:+.3} sec\n  packet count : {}\n  jitter       : {:.3}{}\n  poll interval: {}\n",
        ntpmsg.leap(),
        ntpmsg.version(),
        ntpmsg.mode(),
        ntpmsg.stratum,
        f64::from(ntpmsg.precision).exp2(),
        ntpmsg.precision,
        root_distance,
        if ntpmsg.stratum == 1 {
            String::from_utf8_lossy(&ntpmsg.refid)
                .trim_end_matches('\0')
                .to_owned()
        } else {
            "n/a".into()
        },
        origin - epoch,
        receive - epoch,
        trans - epoch,
        dest - epoch,
        offset,
        delay,
        m.packet_count,
        m.samples_jitter,
        if spike { " spike" } else { "" },
        m.poll_interval_usec / USEC_PER_SEC
    );

    // Right before the clock is changed
    let mut dts = TripleTimestamp::now();
    if !spike {
        dts.realtime = (dts.realtime as f64 + offset * USEC_PER_SEC as f64) as Usec;
        if let Err(e) = manager_adjust_clock(m, offset, leap_sec) {
            log_error_errno!(e, "Failed to call clock_adjtime()");
        }
        let _ = manager_save_time_and_rearm(m, dts.realtime);
        if let Err(e) = touch(SYNCHRONIZED_FILE) {
            log_debug_errno!(e, "Failed to touch {SYNCHRONIZED_FILE}, ignoring");
        }
    }

    m.ntpmsg = ntpmsg;
    m.origin_time = m.trans_time;
    m.dest_time = recv_time;
    m.spike = spike;
    log_debug!(
        "interval/delta/delay/jitter/drift {}s/{:+.3}s/{:.3}s/{:.3}s/{:+}ppm{}",
        m.poll_interval_usec / USEC_PER_SEC,
        offset,
        delay,
        m.samples_jitter,
        m.drift_freq / 65536,
        if spike { " (ignored)" } else { "" }
    );
    emit_changed(m, &["NTPMessage"]);

    if !m.talking {
        m.talking = true;
        let status = format!("Contacted time server {}.", m.current_pretty());
        log_info!("{status}");
        let _ = sd_notify(false, &format!("STATUS={status}"));
    }
    if !spike && !m.synchronized {
        m.synchronized = true;
        log_struct!(
            LOG_INFO,
            [
                "MESSAGE_ID" => SD_MESSAGE_TIME_SYNC,
                "MONOTONIC_USEC" => dts.monotonic,
                "REALTIME_USEC" => dts.realtime,
                "BOOTTIME_USEC" => dts.boottime,
            ],
            "Initial clock synchronization to {}.",
            format_timestamp_style(dts.realtime, TimestampStyle::Us).as_deref().unwrap_or("(null)")
        );
    }
    manager_arm_timer(m, m.poll_interval_usec)
        .map_err(|e| log_error_errno!(e, "Failed to rearm timer"))
}

fn manager_listen_setup(m: &mut Manager) -> Result<Rc<OwnedFd>> {
    if let Some(fd) = &m.server_socket {
        return Ok(fd.clone());
    }
    let family = m.current_address().ok_or(Errno::EHOSTUNREACH)?.family();
    let fd = Rc::new(sd_basic::socket_util::socket(
        family,
        libc::SOCK_DGRAM | libc::SOCK_CLOEXEC,
        0,
    )?);
    let any: IpAddr = if family == libc::AF_INET {
        [0, 0, 0, 0].into()
    } else {
        std::net::Ipv6Addr::UNSPECIFIED.into()
    };
    m.server_socket = Some(fd.clone());
    bind(fd.as_fd(), &Sockaddr::from_in_addr(any, 0))?;
    setsockopt_int(fd.as_fd(), libc::SOL_SOCKET, libc::SO_TIMESTAMPNS, 1)?;
    let dscp_ef = 0xb8;
    let _ = socket_set_option(fd.as_fd(), family, libc::IP_TOS, libc::IPV6_TCLASS, dscp_ef);

    let socket = fd.clone();
    let handler = Rc::new(move |m: &mut Manager, _, fired| match fired {
        Fired::Io { revents, .. } => manager_receive_response(m, socket.as_fd(), revents),
        _ => Ok(()),
    });
    m.event_receive = Some(
        m.daemon
            .event
            .add_io(fd.as_raw_fd(), libc::EPOLLIN as u32, handler)?,
    );
    Ok(fd)
}

fn manager_listen_stop(m: &mut Manager) {
    m.daemon.event.drop_source(&mut m.event_receive);
    m.server_socket = None;
}

// Servers

fn manager_begin(m: &mut Manager) -> Result {
    if m.current_address().is_none() {
        return Err(Errno::EHOSTUNREACH);
    }
    m.talking = false;
    m.missed_replies = NTP_MAX_MISSED_REPLIES;
    if m.poll_interval_usec == 0 {
        m.poll_interval_usec = m.poll_interval_min_usec;
    }

    let status = format!("Connecting to time server {}.", m.current_pretty());
    log_debug!("{status}");
    let _ = sd_notify(false, &format!("STATUS={status}"));

    manager_clock_watch_setup(m)?;
    manager_send_request(m)
}

pub fn manager_set_server_name(m: &mut Manager, n: Option<ServerId>) {
    if m.current_server_name == n {
        return;
    }
    m.current_server_name = n;
    m.current_server_address = None;
    manager_disconnect(m);
    if let Some(n) = m.current_server() {
        log_debug!("Selected server {}.", n.string);
    }
}

/// One of the current server, or none, in which case the server stays.
pub fn manager_set_server_address(m: &mut Manager, a: Option<usize>) {
    if m.current_server_address == a {
        return;
    }
    m.current_server_address = a;
    manager_disconnect(m);
    if let Some(a) = m.current_address() {
        log_debug!(
            "Selected address {} of server {}.",
            server_address_pretty(a),
            m.current_name()
        );
    }
}

/// Goes on with the first address, or with the next server if there is none.
fn use_resolved_addresses(m: &mut Manager, addresses: Vec<Sockaddr>) -> Result {
    let name = m.current_name();
    for a in &addresses {
        log_debug!("Resolved address {} for {name}.", server_address_pretty(a));
    }
    if let Some(n) = m.current_server_name.and_then(|n| m.server_mut(n)) {
        n.addresses.extend(addresses);
    }
    if m.current_server().is_none_or(|n| n.addresses.is_empty()) {
        log_error!("Failed to find suitable address for host {name}.");
        return manager_connect(m);
    }
    manager_set_server_address(m, Some(0));
    manager_begin(m)
}

fn manager_resolve_handler(m: &mut Manager, reply: ResolveReply) -> Result {
    m.daemon.event.drop_source(&mut m.resolve_query);
    let name = m.current_name();
    match reply {
        Err(e) => {
            log_debug!("Failed to resolve {name}: {}", gai_strerror(e));
            manager_connect(m)
        }
        Ok(mut addresses) => {
            addresses.retain(|a| {
                let suitable = matches!(a, Sockaddr::Inet(_) | Sockaddr::Inet6(_));
                if !suitable {
                    log_debug!("Ignoring unsuitable address protocol for {name}.");
                }
                suitable
            });
            use_resolved_addresses(m, addresses)
        }
    }
}

#[derive(Default)]
struct ResolvedAddress {
    ifindex: i32,
    family: i32,
    address: Vec<u8>,
}

/// `dispatch_resolve_hostname_reply()`, only the addresses.
fn dispatch_resolve_hostname_reply(parameters: &Value) -> Result<Vec<ResolvedAddress>> {
    const TABLE: &[DispatchField<ResolvedAddress>] = dispatch_table! { ResolvedAddress;
        "ifindex", _, json::dispatch_ifindex, ifindex, 0;
        "family", _, json::dispatch_address_family, family, MANDATORY;
        "address", VariantType::Array, json::dispatch_byte_array, address, MANDATORY;
    };
    let addresses = parameters
        .get("addresses")
        .and_then(Value::as_array)
        .ok_or(Errno::EINVAL)?;
    addresses
        .iter()
        .map(|v| {
            let mut a = ResolvedAddress::default();
            json::dispatch(v, TABLE, DispatchFlags::LOG, &mut a)?;
            Ok(a)
        })
        .collect()
}

fn manager_resolve_varlink_reply(m: &mut Manager, link: &AttachedClient, reply: Reply) -> Result {
    link.close(m);
    m.resolve_varlink = None;
    let name = m.current_name();
    if let Some(e) = reply.error_id {
        log_debug!("Failed to resolve {name}: {e}");
        return manager_connect(m);
    }
    let entries = match dispatch_resolve_hostname_reply(&reply.parameters) {
        Ok(entries) => entries,
        Err(e) => {
            log_warning_errno!(e, "Failed to parse reply for {name}, ignoring");
            return manager_connect(m);
        }
    };

    let mut addresses = Vec::new();
    for entry in entries {
        let ip: Option<IpAddr> = match entry.family {
            libc::AF_INET => <[u8; 4]>::try_from(entry.address).ok().map(Into::into),
            libc::AF_INET6 => <[u8; 16]>::try_from(entry.address).ok().map(Into::into),
            _ => {
                log_debug!("Ignoring unsuitable address protocol for {name}.");
                continue;
            }
        };
        let Some(ip) = ip else {
            log_warning_errno!(
                Errno::EINVAL,
                "Failed to convert address for {name}, trying next host"
            );
            return manager_connect(m);
        };
        let mut sa = Sockaddr::from_in_addr(ip, 123);
        // Other addresses would only be reachable by that one interface with a scope.
        if let Sockaddr::Inet6(sa) = &mut sa
            && in6_addr_is_link_local(*sa.ip())
        {
            sa.set_scope_id(entry.ifindex as u32);
        }
        addresses.push(sa);
    }
    use_resolved_addresses(m, addresses)
}

/// False if systemd-resolved is not there.
fn manager_resolve_varlink(m: &mut Manager) -> Result<bool> {
    const SD_RESOLVED_NO_VALIDATE: u64 = 1 << 10;
    const SD_RESOLVED_QUERY_TIMEOUT_USEC: Usec = 120 * USEC_PER_SEC;

    let mut link = match Varlink::connect_address("/run/systemd/resolve/io.systemd.Resolve") {
        Ok(link) => link,
        Err(e) => {
            log_debug_errno!(
                e,
                "Failed to connect to systemd-resolved, using getaddrinfo()"
            );
            return Ok(false);
        }
    };
    link.set_description("timesyncd-resolve");
    link.set_relative_timeout(SD_RESOLVED_QUERY_TIMEOUT_USEC);

    // DNSSEC needs a clock that is right, which is what we are about to get.
    let flags = if m.synchronized {
        0
    } else {
        SD_RESOLVED_NO_VALIDATE
    };
    let parameters = Builder::new()
        .string("name", m.current_name().as_str())
        .pair_condition(!socket_ipv6_is_enabled(), "family", libc::AF_INET)
        .unsigned("flags", flags);
    link.invoke("io.systemd.Resolve.ResolveHostname", parameters)
        .map_err(|e| log_error_errno!(e, "Failed to call ResolveHostname()"))?;
    let handler = Rc::new(|m: &mut Manager, link: &AttachedClient, reply| {
        let _ = manager_resolve_varlink_reply(m, link, reply);
    });
    let client = AttachedClient::attach(m, link, 0, handler)
        .map_err(|e| log_error_errno!(e, "Failed to attach Varlink connection to event loop"))?;
    m.resolve_varlink = Some(client);
    Ok(true)
}

fn retry_later(m: &mut Manager, usec: Usec) -> Result {
    let handler = Rc::new(|m: &mut Manager, _, _| manager_connect(m));
    let source = m
        .daemon
        .event
        .add_time_relative(libc::CLOCK_BOOTTIME, usec, 0, handler)
        .map_err(|e| log_error_errno!(e, "Failed to create retry timer"))?;
    m.event_retry = Some(source);
    Ok(())
}

/// The first server of the list to try after that of `current`, and whether all lists have been tried then: runtime (or
/// else system), link, and the fallback list if there is nothing else.
fn next_list(m: &Manager, current: Option<ServerType>) -> (Option<ServerId>, bool) {
    let first = |type_: ServerType| {
        m.servers[type_ as usize]
            .first()
            .map(|n| ServerId { type_, id: n.id })
    };
    let global = || first(ServerType::Runtime).or_else(|| first(ServerType::System));
    let (next, restart) = if matches!(current, None | Some(ServerType::Link)) {
        (global().or_else(|| first(ServerType::Link)), true)
    } else if let Some(link) = first(ServerType::Link) {
        (Some(link), false)
    } else {
        (global(), true)
    };
    (next.or_else(|| first(ServerType::Fallback)), restart)
}

/// Turns to the next address, or else to the next server.
pub fn manager_connect(m: &mut Manager) -> Result {
    manager_disconnect(m);
    m.daemon.event.drop_source(&mut m.event_retry);
    if !m.ratelimit.below() {
        log_debug!("Delaying attempts to contact servers.");
        return retry_later(m, m.connection_retry_usec);
    }

    if let Some(next) = m.current_server_address.map(|a| a + 1)
        && m.current_server().is_some_and(|n| next < n.addresses.len())
    {
        manager_set_server_address(m, Some(next));
        return manager_begin(m);
    }

    let next_name = m.current_server_name.and_then(|n| {
        let list = &m.servers[n.type_ as usize];
        let i = list.iter().position(|s| s.id == n.id)?;
        Some(ServerId {
            type_: n.type_,
            id: list.get(i + 1)?.id,
        })
    });
    if next_name.is_some() {
        manager_set_server_name(m, next_name);
    } else {
        let (next, restart) = next_list(m, m.current_server_name.map(|n| n.type_));
        let Some(next) = next else {
            manager_set_server_name(m, None);
            log_debug!("No server found.");
            return Ok(());
        };
        if restart && !m.exhausted_servers && m.poll_interval_usec > 0 {
            log_debug!("Waiting after exhausting servers.");
            retry_later(m, m.poll_interval_usec)?;
            m.exhausted_servers = true;
            if m.poll_interval_usec < m.poll_interval_max_usec {
                m.poll_interval_usec *= 2;
            }
            return Ok(());
        }
        m.exhausted_servers = false;
        manager_set_server_name(m, Some(next));
    }

    // Ask again, also if we did so before.
    if let Some(n) = m.current_server_name {
        server_name_flush_addresses(m, n);
    }
    let name = m.current_name();
    log_debug!("Resolving {name}...");
    if manager_resolve_varlink(m)? {
        return Ok(());
    }

    // /etc/resolv.conf may have changed.
    unsafe extern "C" {
        #[link_name = "__res_init"]
        fn res_init() -> libc::c_int;
    }
    // SAFETY: only sets up state of the C library.
    unsafe { res_init() };
    let hints = ResolveHints {
        flags: libc::AI_NUMERICSERV | libc::AI_ADDRCONFIG,
        family: if socket_ipv6_is_enabled() {
            libc::AF_UNSPEC
        } else {
            libc::AF_INET
        },
        socktype: libc::SOCK_DGRAM,
    };
    let handler = Rc::new(|m: &mut Manager, reply| {
        let _ = manager_resolve_handler(m, reply);
    });
    let query = resolve_getaddrinfo(&mut m.daemon.event, &name, "123", hints, handler)
        .map_err(|e| log_error_errno!(e, "Failed to create resolver"))?;
    m.resolve_query = Some(query);
    Ok(())
}

pub fn manager_disconnect(m: &mut Manager) {
    m.daemon.event.drop_source(&mut m.resolve_query);
    if let Some(link) = m.resolve_varlink.take() {
        link.close(m);
    }
    m.daemon.event.drop_source(&mut m.event_timer);
    manager_listen_stop(m);
    m.daemon.event.drop_source(&mut m.event_clock_watch);
    m.daemon.event.drop_source(&mut m.event_timeout);
    let _ = sd_notify(false, "STATUS=Idle.");
}

pub fn manager_flush_server_names(m: &mut Manager, type_: ServerType) {
    while let Some(id) = m.servers[type_ as usize].first().map(|n| n.id) {
        server_name_free(m, ServerId { type_, id });
    }
}

// The network

/// Takes over the servers systemd-networkd got from the links. Returns whether that changed anything.
fn manager_network_read_link_servers(m: &mut Manager) -> bool {
    let link = ServerType::Link as usize;
    let ntp = match sd_network_get_ntp() {
        Ok(ntp) => ntp,
        Err(e) => {
            if !matches!(e, Errno::ENOENT | Errno::ENODATA) {
                log_error_errno!(e, "Failed to get link NTP servers");
            }
            let existing = !m.servers[link].is_empty();
            manager_flush_server_names(m, ServerType::Link);
            return existing;
        }
    };

    let mut changed = false;
    let old: Vec<(u64, String)> = m.servers[link]
        .iter()
        .map(|n| (n.id, n.string.clone()))
        .collect();
    for i in &ntp {
        if !dns_name_is_valid_or_address(i) {
            log_error!("Invalid NTP server name or address, ignoring: {i}");
        } else if !m.servers[link].iter().any(|n| n.string == *i) {
            server_name_new(m, ServerType::Link, i);
            changed = true;
        }
    }
    for (id, string) in old {
        if !ntp.contains(&string) {
            server_name_free(
                m,
                ServerId {
                    type_: ServerType::Link,
                    id,
                },
            );
            changed = true;
        }
    }
    changed
}

/// Whether a request is under way, a name is being resolved, or we wait until the next request is due.
fn manager_is_connected(m: &Manager) -> bool {
    m.server_socket.is_some()
        || m.resolve_query.is_some()
        || m.resolve_varlink.is_some()
        || m.event_timer.is_some()
}

fn manager_network_event_handler(m: &mut Manager) -> Result {
    if let Some(monitor) = &m.network_monitor {
        let _ = monitor.flush();
    }
    let changed = manager_network_read_link_servers(m);
    let online = network_is_online();
    let connected = manager_is_connected(m);

    if connected && !online {
        // Nobody misses a server that never answered.
        let level = if m.talking { LOG_INFO } else { LOG_DEBUG };
        log_full!(level, "No network connectivity, watching for changes.");
        manager_disconnect(m);
    } else if (!connected || changed) && online {
        let level = if connected { LOG_DEBUG } else { LOG_INFO };
        log_full!(
            level,
            "Network configuration changed, trying to establish connection."
        );
        if m.current_address().is_some() {
            manager_begin(m)?
        } else {
            manager_connect(m)?
        }
    }
    Ok(())
}

fn manager_network_monitor_listen(m: &mut Manager) -> Result {
    let monitor = match NetworkMonitor::new() {
        Ok(monitor) => monitor,
        Err(Errno::ENOENT) => {
            log_info!(
                "systemd does not appear to be running, not listening for systemd-networkd events."
            );
            return Ok(());
        }
        Err(e) => return Err(e),
    };
    let fd = monitor.as_fd().as_raw_fd();
    m.network_monitor = Some(monitor);
    m.daemon
        .event
        .add_io(
            fd,
            libc::EPOLLIN as u32,
            Rc::new(|m, _, _| manager_network_event_handler(m)),
        )
        .map(drop)
}

pub fn manager_new() -> Result<Manager> {
    let mut m = Manager {
        daemon: Daemon::new()?,
        servers: [const { Vec::new() }; ServerType::COUNT],
        last_server_id: 0,
        ratelimit: RateLimit::new(RATELIMIT_INTERVAL_USEC, RATELIMIT_BURST),
        exhausted_servers: false,
        fallback_set: false,
        network_monitor: None,
        resolve_query: None,
        resolve_varlink: None,
        event_receive: None,
        current_server_name: None,
        current_server_address: None,
        server_socket: None,
        missed_replies: 0,
        packet_count: 0,
        event_timeout: None,
        talking: false,
        trans_time: ZERO_TIMESPEC,
        request_nonce: NtpTs::default(),
        retry_interval: 0,
        connection_retry_usec: DEFAULT_CONNECTION_RETRY_USEC,
        pending: false,
        event_timer: None,
        poll_interval_usec: 0,
        poll_interval_min_usec: NTP_POLL_INTERVAL_MIN_USEC,
        poll_interval_max_usec: NTP_POLL_INTERVAL_MAX_USEC,
        poll_resync: false,
        samples: [Sample::default(); N_SAMPLES],
        samples_idx: 0,
        samples_jitter: 0.0,
        root_distance_max_usec: NTP_ROOT_DISTANCE_MAX_USEC,
        jumped: false,
        drift_freq: 0,
        event_clock_watch: None,
        event_retry: None,
        rtc_local_time: false,
        ntpmsg: NtpMsg::default(),
        origin_time: ZERO_TIMESPEC,
        dest_time: ZERO_TIMESPEC,
        spike: false,
        synchronized: std::path::Path::new(SYNCHRONIZED_FILE).exists(),
        event_save_time: None,
        save_time_interval_usec: DEFAULT_SAVE_TIME_INTERVAL_USEC,
        deferred_ntp_server_event_source: None,
        ntp_server_changed: [false; ServerType::COUNT],
    };
    set_signal_exit(&mut m)?;
    if let Err(e) = add_sigrtmin18(&mut m.daemon.event) {
        log_debug_errno!(e, "Failed to install SIGRTMIN+18 signal handler, ignoring");
    }
    if let Err(e) = add_memory_pressure(&mut m.daemon.event) {
        log_debug_errno!(
            e,
            "Failed to allocate memory pressure event source, ignoring"
        );
    }
    m.daemon.set_watchdog();
    manager_network_monitor_listen(&mut m)?;
    manager_network_read_link_servers(&mut m);
    Ok(m)
}

// The time for the next boot

pub fn manager_setup_save_time_event(m: &mut Manager) -> Result {
    if m.save_time_interval_usec == USEC_INFINITY {
        return Ok(());
    }
    if let Some(source) = m.event_save_time {
        if m.daemon.event.enabled(source) != Enabled::Off {
            return Ok(());
        }
        m.daemon.event.drop_source(&mut m.event_save_time);
    }
    let handler = Rc::new(|m: &mut Manager, _, _| {
        let _ = manager_save_time_and_rearm(m, USEC_INFINITY);
        Ok(())
    });
    let source = m
        .daemon
        .event
        .add_time_relative(
            libc::CLOCK_BOOTTIME,
            m.save_time_interval_usec,
            10 * USEC_PER_SEC,
            handler,
        )
        .map_err(|e| log_error_errno!(e, "Failed to reset event source for saving time"))?;
    m.daemon.event.set_description(source, "save-time");
    m.event_save_time = Some(source);
    Ok(())
}

/// `t` can be more accurate than the clock, which the kernel may only adjust slowly. `USEC_INFINITY` for the clock.
fn manager_save_time_and_rearm(m: &mut Manager, t: Usec) -> Result {
    if let Err(e) = touch_file(
        TIMESYNCD_CLOCK_FILE,
        false,
        t,
        UID_INVALID,
        GID_INVALID,
        MODE_INVALID,
    ) {
        log_debug_errno!(e, "Failed to update {TIMESYNCD_CLOCK_FILE}, ignoring");
    }
    manager_setup_save_time_event(m)
}

// Announcements on the bus

fn emit_changed(m: &mut Manager, names: &[&str]) {
    if let Some(bus) = m.daemon.bus().filter(|bus| bus.is_ready()) {
        bus_emit_properties_changed(
            m,
            &bus,
            "/org/freedesktop/timesync1",
            "org.freedesktop.timesync1.Manager",
            names,
        );
    }
}

fn on_deferred_ntp_server(m: &mut Manager) {
    m.daemon
        .event
        .drop_source(&mut m.deferred_ntp_server_event_source);
    let changed = std::mem::take(&mut m.ntp_server_changed);
    let names: Vec<&str> = ServerType::ALL
        .iter()
        .filter(|t| changed[**t as usize])
        .map(|t| match t {
            ServerType::System => "SystemNTPServers",
            ServerType::Fallback => "FallbackNTPServers",
            ServerType::Link => "LinkNTPServers",
            ServerType::Runtime => "RuntimeNTPServers",
        })
        .collect();
    emit_changed(m, &names);
}

pub fn bus_manager_emit_ntp_server_changed(m: &mut Manager, type_: ServerType) {
    m.ntp_server_changed[type_ as usize] = true;
    if m.deferred_ntp_server_event_source.is_some() {
        return;
    }
    let handler = Rc::new(|m: &mut Manager, _, _| {
        on_deferred_ntp_server(m);
        Ok(())
    });
    match m.daemon.event.add_defer(handler) {
        Ok(source) => {
            m.daemon
                .event
                .set_description(source, "deferred-ntp-server");
            m.deferred_ntp_server_event_source = Some(source);
        }
        Err(e) => {
            log_error_errno!(e, "Failed to allocate ntp server event source");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::timesyncd_conf::{manager_parse_fallback_string, manager_parse_server_string};

    /// Upstream's test-timesync.c.
    #[test]
    fn parse_fallback_string() {
        let mut m = manager_new().unwrap();
        assert!(!m.fallback_set);
        manager_parse_server_string(&mut m, ServerType::Fallback, "").unwrap();
        assert!(m.fallback_set);
        m.fallback_set = false;
        manager_parse_fallback_string(&mut m, "").unwrap();
        assert!(m.fallback_set);
        m.fallback_set = false;
        assert!(m.servers[ServerType::Fallback as usize].is_empty());
        manager_parse_fallback_string(&mut m, "time1.foobar.com time2.foobar.com").unwrap();
        assert!(m.fallback_set && !m.servers[ServerType::Fallback as usize].is_empty());
    }

    #[test]
    fn parse_server_string() {
        let mut m = manager_new().unwrap();
        manager_parse_server_string(
            &mut m,
            ServerType::System,
            "time1.foobar.com 1.2.3.4 time1.foobar.com",
        )
        .unwrap();
        let names = |m: &Manager, t: ServerType| {
            m.servers[t as usize]
                .iter()
                .map(|n| n.string.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            names(&m, ServerType::System),
            ["time1.foobar.com", "1.2.3.4"]
        );
        manager_parse_server_string(&mut m, ServerType::System, "a..b time2.foobar.com").unwrap();
        assert_eq!(
            names(&m, ServerType::System),
            ["time1.foobar.com", "1.2.3.4", "time2.foobar.com"]
        );

        manager_parse_fallback_string(&mut m, "x").unwrap();
        manager_parse_fallback_string(&mut m, "y").unwrap();
        assert_eq!(names(&m, ServerType::Fallback), ["x"]);
        manager_flush_server_names(&mut m, ServerType::System);
        assert!(names(&m, ServerType::System).is_empty());
    }

    #[test]
    fn lists_take_turns() {
        let mut m = manager_new().unwrap();
        manager_flush_server_names(&mut m, ServerType::Link);
        let next = |m: &Manager, t| {
            let (next, restart) = next_list(m, t);
            (next.map(|n| n.type_), restart)
        };
        assert_eq!(next(&m, None), (None, true));
        server_name_new(&mut m, ServerType::Fallback, "f");
        assert_eq!(next(&m, None), (Some(ServerType::Fallback), true));
        server_name_new(&mut m, ServerType::Link, "l");
        assert_eq!(next(&m, None), (Some(ServerType::Link), true));
        server_name_new(&mut m, ServerType::System, "s");
        assert_eq!(next(&m, None), (Some(ServerType::System), true));
        assert_eq!(
            next(&m, Some(ServerType::System)),
            (Some(ServerType::Link), false)
        );
        server_name_new(&mut m, ServerType::Runtime, "r");
        assert_eq!(
            next(&m, Some(ServerType::Link)),
            (Some(ServerType::Runtime), true)
        );
    }

    #[test]
    fn poll_interval_and_spikes() {
        let mut m = manager_new().unwrap();
        m.poll_interval_usec = m.poll_interval_min_usec;
        for _ in 0..4 {
            assert!(!manager_sample_spike_detection(&mut m, 0.001, 0.01));
            manager_adjust_poll(&mut m, 0.001, false);
        }
        assert_eq!(m.poll_interval_usec, m.poll_interval_min_usec * 16);
        // Further off than the best sample can be wrong, but not than this one can be.
        assert!(manager_sample_spike_detection(&mut m, 0.1, 0.5));
        manager_adjust_poll(&mut m, 0.1, true);
        assert_eq!(m.poll_interval_usec, m.poll_interval_min_usec * 8);
        manager_adjust_poll(&mut m, 1.0, false);
        assert_eq!(m.poll_interval_usec, m.poll_interval_min_usec);
    }
}
