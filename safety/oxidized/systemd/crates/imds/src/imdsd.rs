//! systemd-imdsd: `src/imds/imdsd.c`, a client for the instance metadata services of cloud providers.
//!
//! - These services are heavily rate-limited, so requests are made in one place, and cached.
//! - Access to the address of the service is generally prohibited by a route, which the firewall mark 0x7FFF0815 gets
//!   around.
//! - Without a hint which network interface to use there is a process like this one for each of them, asked by Varlink.
//! - It runs under its own UID, but with `CAP_NET_ADMIN`.

sd_basic::link_shared_library!();

sd_basic::dlopen_notes! {
    required: "libcurl.so.4";
}

mod imdsd_args;
mod imdsd_setup;

use sd_basic::stdio::stdout;
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::Write;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::process::ExitCode;
use std::rc::Rc;

use nix::fcntl::{OFlag, open, openat};
use nix::sys::socket::{setsockopt, sockopt};
use nix::sys::stat::{Mode, fchmod};
use nix::unistd::{UnlinkatFlags, getuid, unlinkat};
use sd_basic::build_path::pin_callout_binary;
use sd_basic::chase::{ChaseFlags, chase};
use sd_basic::config::LIBEXECDIR;
use sd_basic::const_concat;
use sd_basic::copy::{CopyFlags, copy_bytes};
use sd_basic::env_util::secure_getenv;
use sd_basic::escape::{ShellEscapeFlags, quote_command_line, xescape};
use sd_basic::exit_status::EXIT_NOTCONFIGURED;
use sd_basic::fileio::{
    WriteStringFileFlags, read_full_file_at, read_one_line_file_at, write_string_file_at,
};
use sd_basic::format_ifname::format_ifname;
use sd_basic::io_util::loop_write;
use sd_basic::log::{LOG_DEBUG, LOG_ERR, LOG_INFO, LOG_WARNING, log_get_max_level};
use sd_basic::path_util::filename_is_valid;
use sd_basic::socket_util::{ifname_valid, socket_set_unicast_if};
use sd_basic::string_util::{MakeCStringMode, make_cstring, string_has_cc};
use sd_basic::time::{USEC_PER_MSEC, USEC_PER_SEC, Usec, format_timespan, now, usec_add};
use sd_basic::tmpfile_util::{LinkTmpfileFlags, link_tmpfile_at, open_tmpfile_linkable_at};
use sd_basic::xattr_util::{fgetxattr_malloc, xsetxattr_full};
use sd_basic::{Errno, Result, log_debug, log_error_errno, log_full_errno, log_full_errno_field};
use sd_bus::Bus;
use sd_daemon_shared::bus_event::bus_attach_event;
use sd_daemon_shared::bus_polkit::varlink_verify_polkit_async;
use sd_daemon_shared::daemon::{Daemon, event_loop};
use sd_daemon_shared::varlink_event::varlink_server_loop_auto;
use sd_daemon_shared::{AttachedClient, VarlinkLink, VarlinkServer, application};
use sd_event::{Enabled, EventLoop, SourceId};
use sd_netlink::netlink_types_rtnl::{RTM_GETADDR, RTM_NEWADDR};
use sd_netlink::netlink_util::{
    rtnl_get_ifname_full, rtnl_resolve_interface, rtnl_resolve_interface_or_warn,
};
use sd_netlink::{EventNetlink, Message, Netlink, NetlinkSlot};
use sd_shared::curl_util::{
    CURLE_OK, CURLOPT_CUSTOMREQUEST, CURLOPT_LOCALPORT, CURLOPT_LOCALPORTRANGE, CURLSOCKTYPE_IPCXN,
    CURLcode, CurlEasy, CurlGlue, CurlSlot, HasCurl, curl_easy_strerror, curl_glue_make,
    curl_glue_new, curl_glue_perform_async, curl_slot_unref, dlopen_curl,
};
use sd_shared::log_full_synthetic;
use sd_shared::main_func::{log_setup, main_function_with_positive_failure};
use sd_varlink::interfaces::varlink_io_systemd_instance_metadata::VL_INTERFACE_IO_SYSTEMD_INSTANCE_METADATA;
use sd_varlink::json::{
    self, Builder, DispatchField, DispatchFlags, FormatFlags, MANDATORY, ParseFlags, Value,
    VariantType, dispatch, dispatch_bool, dispatch_enum, dispatch_ifindex, dispatch_string,
    dispatch_uint32, dispatch_uint64, dispatch_unbase64,
};
use sd_varlink::varlink_util::varlink_server_new;
use sd_varlink::{MethodFlags, Reply, ServerFlags, Varlink, dispatch_table, error_to_errno};

use imdsd_args::{
    Args, credential_server_info, environment_server_info, parse_argv, parse_proc_cmdline,
    smbios_server_info,
};
use imdsd_setup::{setup_address_rrs, setup_network};
use systemd_imds::imds_util::{IMDS_WELL_KNOWN_ALL, ImdsWellKnown, imds_key_is_valid};

const TOKEN_SIZE_MAX: usize = 4096;
const DATA_SIZE_MAX: u64 = 4 * 1024 * 1024;
const REFRESH_USEC_MIN: Usec = USEC_PER_SEC;
/// A bit shorter than the default timeout of method calls with D-Bus and Varlink.
const DIRECT_OVERALL_TIMEOUT_USEC: Usec = 40 * USEC_PER_SEC;
const INDIRECT_OVERALL_TIMEOUT_USEC: Usec = DIRECT_OVERALL_TIMEOUT_USEC + 5 * USEC_PER_SEC;
const RETRY_MIN_USEC: Usec = 20 * USEC_PER_MSEC;
const RETRY_MAX_USEC: Usec = 3 * USEC_PER_SEC;
const RETRY_MAX: u32 = 10;

const CURLE_COULDNT_CONNECT: CURLcode = 7;
const CURLE_WRITE_ERROR: CURLcode = 23;
const CURLE_OPERATION_TIMEDOUT: CURLcode = 28;
const CURLE_GOT_NOTHING: CURLcode = 52;
const CURLE_SEND_ERROR: CURLcode = 55;
const CURLE_RECV_ERROR: CURLcode = 56;

const VL_KEY_NOT_FOUND: &str = "io.systemd.InstanceMetadata.KeyNotFound";
const VL_WELL_KNOWN_KEY_UNSET: &str = "io.systemd.InstanceMetadata.WellKnownKeyUnset";
const VL_NOT_AVAILABLE: &str = "io.systemd.InstanceMetadata.NotAvailable";
const VL_COMMUNICATION_FAILURE: &str = "io.systemd.InstanceMetadata.CommunicationFailure";
const VL_TIMEOUT: &str = "io.systemd.InstanceMetadata.Timeout";
const VL_NOT_SUPPORTED: &str = "io.systemd.InstanceMetadata.NotSupported";

/// Another process like this one, for one network interface.
struct ChildData {
    link: AttachedClient,
    /// There is news about the interface, so the request is worth another try.
    retry: bool,
}

struct Context {
    args: Rc<Args>,

    // These are shared between requests.
    daemon: Daemon<Self>,
    rtnl: Option<Netlink>,
    rtnl_event: Option<EventNetlink<Self>>,
    /// For polkit
    system_bus: Option<Bus>,
    glue: Option<CurlGlue<Self>>,
    /// What we have of the token
    token: Vec<u8>,
    /// The same, once it is complete and validated
    token_string: Option<String>,
    cache_dir_fd: Option<OwnedFd>,

    // These are about the current request.
    ifindex: i32,
    /// `CLOCK_BOOTTIME`
    timestamp: Usec,
    cache_fd: Option<OwnedFd>,
    cache_filename: Option<String>,
    cache_temporary_filename: Option<String>,
    data_size: u64,
    refresh_usec: Usec,
    key: Option<String>,
    well_known: Option<ImdsWellKnown>,
    write_stdout: bool,
    write_iovec: Vec<u8>,
    cache: bool,
    wait: bool,
    current_link: Option<VarlinkLink<Self>>,
    fwmark: Option<u32>,
    overall_timeout_source: Option<SourceId>,

    // If we know the interface, we go to the network ourselves.
    slot_token: Option<CurlSlot<Self>>,
    slot_data: Option<CurlSlot<Self>>,
    retry_source: Option<SourceId>,
    n_retry: u32,

    // Otherwise these do.
    child_data: BTreeMap<i32, ChildData>,
    address_change_slot: Option<NetlinkSlot>,
}

application!(Context, daemon);

impl HasCurl for Context {
    fn exiting(&mut self) -> bool {
        self.daemon.exit_code().is_some()
    }
}

/// On behalf of a client nothing is logged above debug level.
macro_rules! context_log {
    ($c:expr, $level:expr, $($arg:tt)+) => {
        sd_basic::log_full!($c.log_level($level), $($arg)+)
    };
}

macro_rules! context_log_errno {
    ($c:expr, $level:expr, $e:expr, $($arg:tt)+) => {
        log_full_errno!($c.log_level($level), $e, $($arg)+)
    };
}

macro_rules! context_log_synthetic {
    ($c:expr, $level:expr, $e:expr, $($arg:tt)+) => {
        log_full_synthetic!($c.log_level($level), $e, $($arg)+)
    };
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CacheResult {
    Disabled,
    Hit,
    Miss,
    /// There is an entry which says so.
    KeyNotFound,
    NotCacheable,
}

impl Context {
    fn new(args: Args, daemon: Daemon<Self>) -> Self {
        Self {
            args: Rc::new(args),
            daemon,
            rtnl: None,
            rtnl_event: None,
            system_bus: None,
            glue: None,
            token: Vec::new(),
            token_string: None,
            cache_dir_fd: None,
            ifindex: 0,
            timestamp: 0,
            cache_fd: None,
            cache_filename: None,
            cache_temporary_filename: None,
            data_size: 0,
            refresh_usec: 0,
            key: None,
            well_known: None,
            write_stdout: false,
            write_iovec: Vec::new(),
            cache: false,
            wait: false,
            current_link: None,
            fwmark: None,
            overall_timeout_source: None,
            slot_token: None,
            slot_data: None,
            retry_source: None,
            n_retry: 0,
            child_data: BTreeMap::new(),
            address_change_slot: None,
        }
    }

    fn log_level(&self, level: i32) -> i32 {
        if self.current_link.is_some() {
            LOG_DEBUG
        } else {
            level
        }
    }

    /// Whether we were asked for something.
    fn has_key(&self) -> bool {
        self.key.is_some() || self.well_known.is_some()
    }
}

fn unlink_cache(c: &Context, name: &str) {
    if let Some(dir_fd) = &c.cache_dir_fd {
        let _ = unlinkat(dir_fd, name, UnlinkatFlags::NoRemoveDir);
    }
}

fn context_flush_token(c: &mut Context) {
    unlink_cache(c, "token");
    c.token.clear();
    c.token_string = None;
}

/// Forgets everything, up to the point where the current request can be started again.
fn context_reset_for_refresh(c: &mut Context) {
    let slot = c.slot_token.take();
    curl_slot_unref(c, slot);
    let slot = c.slot_data.take();
    curl_slot_unref(c, slot);

    c.cache_fd = None;
    c.cache_filename = None;
    if let Some(name) = c.cache_temporary_filename.take() {
        unlink_cache(c, &name);
    }

    c.write_iovec = Vec::new();

    for (_, cd) in std::mem::take(&mut c.child_data) {
        cd.link.close(c);
    }
    c.data_size = 0;

    if let Some(source) = c.retry_source {
        let _ = c.daemon.event.set_enabled(source, Enabled::Off);
    }
}

/// Forgets everything about the current request.
fn context_reset_full(c: &mut Context) {
    context_reset_for_refresh(c);
    c.key = None;
    c.well_known = None;
    c.current_link = None;
    if let (Some(rtnl), Some(slot)) = (&c.rtnl_event, c.address_change_slot.take()) {
        rtnl.disconnect(slot);
    }
    c.daemon.event.drop_source(&mut c.retry_source);
    c.daemon.event.drop_source(&mut c.overall_timeout_source);
    c.cache_dir_fd = None;
}

fn context_new_request(c: &mut Context) {
    context_reset_full(c);

    c.ifindex = 0;
    c.timestamp = now(libc::CLOCK_BOOTTIME);
    c.refresh_usec = c.args.refresh_usec;
    c.cache = c.args.cache;
    c.wait = c.args.wait;
    c.fwmark = c.args.fwmark;
    c.n_retry = 0;
}

/// Ends the current request without success. The client gets `varlink_error`, or the errno if there is none.
fn context_fail_full(c: &mut Context, e: Errno, varlink_error: Option<&str>) {
    match varlink_error {
        Some(id) => {
            log_full_errno_field!(c.log_level(LOG_ERR), e, "Operation failed ({id}).");
        }
        None => context_log!(
            c,
            LOG_ERR,
            "Operation failed ({}).",
            sd_basic::errno::strerror(e)
        ),
    }

    match (&c.current_link, varlink_error) {
        (Some(link), Some(id)) => drop(link.error(id, Value::NULL)),
        (Some(link), None) => drop(link.error_errno(e)),
        (None, _) => c.daemon.exit_on_failure(Err(e)),
    }

    context_reset_full(c);
}

fn context_fail(c: &mut Context, e: Errno) {
    context_fail_full(c, e, None);
}

fn context_success(c: &mut Context) {
    context_log!(c, LOG_DEBUG, "Operation succeeded.");

    if let Some(link) = &c.current_link {
        let mut reply = Builder::new().base64("data", &c.write_iovec);
        if c.ifindex > 0 {
            reply = reply.integer("interface", c.ifindex);
        }
        if let Err(e) = link.reply(reply.build()) {
            context_log_errno!(
                c,
                LOG_WARNING,
                e,
                "Failed to reply to Varlink call, ignoring"
            );
        }
    } else {
        c.daemon.exit(0);
    }

    context_reset_full(c);
}

/// Returns whether curl may use the socket.
fn setsockopt_callback(c: &mut Context, fd: i32, purpose: i32) -> bool {
    if purpose != CURLSOCKTYPE_IPCXN {
        return true;
    }

    // SAFETY: curl keeps its socket open while it calls us.
    let fd = unsafe { BorrowedFd::borrow_raw(fd) };
    if let Err(e) = socket_set_unicast_if(fd, libc::AF_UNSPEC, c.ifindex) {
        context_log_errno!(c, LOG_ERR, e, "Failed to bind HTTP socket to interface");
        return false;
    }
    if let Some(mark) = c.fwmark
        && let Err(e) = setsockopt(&fd, sockopt::Mark, &mark)
    {
        context_log_errno!(c, LOG_ERR, e, "Failed to set firewall mark on HTTP socket");
        return false;
    }
    true
}

/// The well-known key and the one we were given, together.
fn context_combine_key(c: &Context) -> Result<String> {
    match c.well_known {
        None | Some(ImdsWellKnown::Base) => c.key.clone().ok_or(Errno::ENODATA),
        Some(wk) => {
            let wk = c.args.well_known_key[wk as usize]
                .as_ref()
                .ok_or(Errno::ENODATA)?;
            Ok(format!("{wk}{}", c.key.as_deref().unwrap_or_default()))
        }
    }
}

/// Where the cache is, None if it is not to be used.
fn context_get_runtime_directory(c: &Context) -> Option<String> {
    if !c.cache {
        context_log!(c, LOG_DEBUG, "Cache disabled.");
        return None;
    }
    let e = secure_getenv("RUNTIME_DIRECTORY");
    if e.is_none() {
        context_log!(
            c,
            LOG_DEBUG,
            "Not using cache as $RUNTIME_DIRECTORY is not set."
        );
    }
    e
}

fn open_runtime_directory(c: &Context, path: &str) -> Result<OwnedFd> {
    open(path, OFlag::O_PATH | OFlag::O_CLOEXEC, Mode::empty())
        .map_err(|e| context_log_errno!(c, LOG_ERR, e, "Failed to open runtime directory"))
}

/// Remembers the interface, so that we do not have to try all of them the next time.
fn context_save_ifname(c: &mut Context) -> Result {
    if c.ifindex <= 0 {
        return Ok(());
    }
    let Some(d) = context_get_runtime_directory(c) else {
        return Ok(());
    };
    let dirfd = open_runtime_directory(c, &d)?;

    let (ifname, _) = rtnl_get_ifname_full(&mut c.rtnl, c.ifindex).map_err(|e| {
        context_log_errno!(
            c,
            LOG_ERR,
            e,
            "Failed to resolve interface index {}",
            c.ifindex
        )
    })?;

    write_string_file_at(
        dirfd.as_fd(),
        "ifname",
        &ifname,
        WriteStringFileFlags::CREATE | WriteStringFileFlags::ATOMIC,
    )
    .map_err(|e| context_log_errno!(c, LOG_ERR, e, "Failed to write 'ifname' file"))
}

fn open_cache_directory(c: &Context, runtime_directory: &str) -> Result<OwnedFd> {
    let ifname = format_ifname(c.ifindex)
        .map_err(|e| context_log_errno!(c, LOG_ERR, e, "Failed to format interface name"))?;
    if !filename_is_valid(&ifname) {
        return Err(context_log_synthetic!(
            c,
            LOG_ERR,
            Errno::EINVAL,
            "Network interface name '{ifname}' is not a valid filename, refusing."
        ));
    }
    chase(
        &format!("cache/{ifname}"),
        Some(runtime_directory),
        ChaseFlags::PROHIBIT_SYMLINKS
            | ChaseFlags::MKDIR_0755
            | ChaseFlags::MUST_BE_DIRECTORY
            | ChaseFlags::PREFIX_ROOT,
    )
    .and_then(|chased| chased.fd.ok_or(Errno::ENOENT))
    .map_err(|e| context_log_errno!(c, LOG_ERR, e, "Failed to open cache directory"))
}

/// What the file says, None if that is of no use.
fn read_cache_file(c: &mut Context, fd: BorrowedFd, name: &str) -> Result<Option<CacheResult>> {
    context_log!(c, LOG_DEBUG, "Found cached file '{name}'.");

    let d = fgetxattr_malloc(fd, "user.imds.timestamp").map_err(|e| {
        context_log_errno!(c, LOG_ERR, e, "Failed to read timestamp from cache file")
    })?;
    let Ok(timestamp) = <[u8; 8]>::try_from(d.as_slice()) else {
        return Err(context_log_errno!(
            c,
            LOG_ERR,
            Errno::EBADMSG,
            "Invalid timestamp xattr on cache file '{name}'"
        ));
    };

    if usec_add(Usec::from_ne_bytes(timestamp), c.refresh_usec) <= c.timestamp {
        context_log!(
            c,
            LOG_DEBUG,
            "Cached data is older than '{}', ignoring.",
            format_timespan(c.refresh_usec, 0)
        );
        unlink_cache(c, name);
        return Ok(None);
    }

    let result = match fgetxattr_malloc(fd, "user.imds.result") {
        // Without that attribute there is data.
        Err(Errno::ENODATA) => {
            if c.write_stdout {
                // SAFETY: standard output stays open.
                let output = unsafe { BorrowedFd::borrow_raw(libc::STDOUT_FILENO) };
                copy_bytes(fd, output, u64::MAX, CopyFlags::empty()).map_err(|e| {
                    context_log_errno!(
                        c,
                        LOG_ERR,
                        e,
                        "Failed to write cached data to standard output"
                    )
                })?;
            } else {
                c.write_iovec = read_full_file_at(fd, "")
                    .map_err(|e| context_log_errno!(c, LOG_ERR, e, "Failed to read cache data"))?;
            }
            return Ok(Some(CacheResult::Hit));
        }
        r => r.map_err(|e| {
            context_log_errno!(
                c,
                LOG_ERR,
                e,
                "Failed to read 'user.imds.result' extended attribute"
            )
        })?,
    };
    if result == b"key-not-found" {
        return Ok(Some(CacheResult::KeyNotFound));
    }

    context_log!(
        c,
        LOG_WARNING,
        "Unexpected 'user.imds.result' extended attribute value, ignoring: {}",
        String::from_utf8_lossy(&result)
    );
    unlink_cache(c, name);
    Ok(None)
}

#[derive(Default)]
struct CachedToken {
    token: Option<String>,
    until: u64,
}

fn read_cached_token(c: &mut Context, dir_fd: BorrowedFd) -> Result {
    static TABLE: &[DispatchField<CachedToken>] = dispatch_table! { CachedToken;
        "token", VariantType::String, dispatch_string, token, MANDATORY;
        "validUntilUSec", _, dispatch_uint64, until, MANDATORY;
    };

    let r = read_full_file_at(dir_fd, "token")
        .and_then(|text| Ok(json::parse(text, ParseFlags::empty())?));
    let j = match r {
        Err(Errno::ENOENT) => {
            log_full_errno_field!(LOG_DEBUG, Errno::ENOENT, "No cached token");
            return Ok(());
        }
        r => r.map_err(|e| context_log_errno!(c, LOG_ERR, e, "Failed to read cached token"))?,
    };

    let mut d = CachedToken::default();
    dispatch(&j, TABLE, DispatchFlags::ALLOW_EXTENSIONS, &mut d).map_err(|e| {
        context_log_errno!(
            c,
            LOG_ERR,
            Errno::from(e),
            "Failed to decode cached token data"
        )
    })?;

    if d.until > c.timestamp {
        c.token_string = d.token;
        context_log!(c, LOG_INFO, "Reusing cached token.");
    } else {
        context_log!(c, LOG_DEBUG, "Cached token is stale, not using.");
    }
    Ok(())
}

/// Looks for the current request in the cache, if there is one.
fn context_process_cache(c: &mut Context) -> Result<CacheResult> {
    if c.cache_dir_fd.is_none() {
        let Some(e) = context_get_runtime_directory(c) else {
            return Ok(CacheResult::Disabled);
        };
        c.cache_dir_fd = Some(open_cache_directory(c, &e)?);
    }

    let k = context_combine_key(c)
        .map_err(|e| context_log_errno!(c, LOG_ERR, e, "Failed to combine IMDS key"))?;
    let name = format!("key-{}", xescape(&k, "/."));
    if !filename_is_valid(&name) {
        context_log!(
            c,
            LOG_WARNING,
            "Cache filename for '{name}' is not valid, not caching."
        );
        return Ok(CacheResult::NotCacheable);
    }
    c.cache_filename = Some(name.clone());

    // Not borrowed from the context, which what follows changes.
    let Some(dir_fd) = &c.cache_dir_fd else {
        return Err(Errno::EBADF);
    };
    let dir_fd = dir_fd
        .try_clone()
        .map_err(|e| sd_basic::errno::errno_of(&e))?;

    let flags = OFlag::O_RDONLY | OFlag::O_CLOEXEC;
    match openat(&dir_fd, name.as_str(), flags, Mode::empty()) {
        Err(Errno::ENOENT) => (),
        Err(e) => {
            return Err(context_log_errno!(
                c,
                LOG_ERR,
                e,
                "Failed to open cache file '{name}'"
            ));
        }
        Ok(fd) => {
            if let Some(result) = read_cache_file(c, fd.as_fd(), &name)? {
                return Ok(result);
            }
        }
    }

    // The token at least might still be good.
    read_cached_token(c, dir_fd.as_fd())?;
    Ok(CacheResult::Miss)
}

fn context_fail_cached_key_not_found(c: &mut Context) -> Errno {
    let e = context_log_synthetic!(c, LOG_ERR, Errno::ENOENT, "Cache reports: key not found");
    context_fail_full(c, e, Some(VL_KEY_NOT_FOUND));
    e
}

/// Starts the current request once more, after `context_reset_for_refresh()`.
fn context_restart(c: &mut Context) {
    // Another instance might have found something in the meantime.
    let r = match context_process_cache(c) {
        Ok(CacheResult::Hit) => {
            context_success(c);
            return;
        }
        Ok(CacheResult::KeyNotFound) => {
            context_fail_cached_key_not_found(c);
            return;
        }
        r => r.map(drop),
    };
    if let Err(e) = r
        .and_then(|()| context_acquire_token(c))
        .and_then(|()| context_acquire_data(c))
    {
        context_fail(c, e);
    }
}

type TimeHandler = fn(&mut Context);

/// `event_reset_time_relative()`
fn reset_time_relative(
    event: &mut EventLoop<Context>,
    source: &mut Option<SourceId>,
    usec: Usec,
    handler: TimeHandler,
    description: &'static str,
) -> Result {
    event.drop_source(source);
    let id = event.add_time_relative(
        libc::CLOCK_BOOTTIME,
        usec,
        0,
        Rc::new(move |c, _, _| {
            handler(c);
            Ok(())
        }),
    )?;
    event.set_description(id, description);
    *source = Some(id);
    Ok(())
}

fn on_retry(c: &mut Context) {
    context_log!(c, LOG_DEBUG, "Retrying...");
    context_restart(c);
}

fn retry_limit_reached(c: &Context) -> Result {
    if c.n_retry >= RETRY_MAX {
        return Err(context_log_synthetic!(
            c,
            LOG_ERR,
            Errno::EUCLEAN,
            "Retry limits reached, refusing."
        ));
    }
    Ok(())
}

/// Tries again later. `EUCLEAN` if we have done that too often.
fn context_schedule_retry(c: &mut Context) -> Result {
    retry_limit_reached(c)?;

    // Exponential, and new tokens count, too.
    let interval = (RETRY_MIN_USEC << c.n_retry).min(RETRY_MAX_USEC);
    c.n_retry += 1;
    context_log!(
        c,
        LOG_DEBUG,
        "Retry attempt #{} in {}...",
        c.n_retry,
        format_timespan(interval, USEC_PER_MSEC)
    );

    context_reset_for_refresh(c);

    reset_time_relative(
        &mut c.daemon.event,
        &mut c.retry_source,
        interval,
        on_retry,
        "imds-retry",
    )
    .map_err(|e| context_log_errno!(c, LOG_ERR, e, "Failed to reset retry timer event source"))
}

/// Checks what means the same for the token and the data, None for an error that might go away. See
/// <https://docs.aws.amazon.com/AWSEC2/latest/UserGuide/instancedata-data-retrieval.html#instance-metadata-returns> and
/// <https://learn.microsoft.com/en-us/azure/virtual-machines/instance-metadata-service#rate-limiting>.
fn context_acquire_http_status(
    c: &Context,
    status: std::result::Result<i64, CURLcode>,
) -> Result<Option<i64>> {
    let status = status.map_err(|code| {
        context_log_synthetic!(
            c,
            LOG_ERR,
            Errno::EIO,
            "Failed to retrieve response code: {}",
            curl_easy_strerror(code)
        )
    })?;

    context_log!(c, LOG_DEBUG, "Got HTTP error code {status}.");

    match status {
        403 => Err(context_log_synthetic!(
            c,
            LOG_ERR,
            Errno::EADDRNOTAVAIL,
            "IMDS is not available"
        )),
        // The first is used by AWS and GCP, the second by Azure and GCP.
        503 | 429 => Ok(None),
        ..200 | 601.. => Err(context_log_synthetic!(
            c,
            LOG_ERR,
            Errno::EIO,
            "HTTP request finished with unexpected code {status}."
        )),
        _ => Ok(Some(status)),
    }
}

fn context_validate_token_http_status(c: &Context, status: i64) -> Result {
    if status >= 300 {
        return Err(context_log_synthetic!(
            c,
            LOG_ERR,
            Errno::EIO,
            "HTTP request for token finished with unexpected code {status}."
        ));
    }
    Ok(())
}

/// Remembers that there is no such key.
fn cache_negative_entry(c: &mut Context, key: &str) -> Result {
    let (Some(fd), Some(dir_fd), Some(name)) = (&c.cache_fd, &c.cache_dir_fd, &c.cache_filename)
    else {
        return Ok(());
    };
    if let Err(e) = xsetxattr_full(fd.as_fd(), "", 0, "user.imds.result", b"key-not-found", 0) {
        context_log_errno!(
            c,
            LOG_DEBUG,
            e,
            "Failed to set result xattr on '{name}', ignoring"
        );
        return Ok(());
    }
    link_tmpfile_at(
        fd.as_fd(),
        dir_fd.as_fd(),
        c.cache_temporary_filename.as_deref(),
        name,
        LinkTmpfileFlags::REPLACE,
    )
    .map_err(|e| context_log_errno!(c, LOG_ERR, e, "Failed to move cache file into place"))?;
    c.cache_fd = None;
    c.cache_temporary_filename = None;

    context_log!(c, LOG_DEBUG, "Cached negative entry for '{key}'.");
    Ok(())
}

/// Returns false if the request was started again.
fn context_validate_data_http_status(c: &mut Context, status: i64) -> Result<bool> {
    if status == 401 && c.args.token_url.is_some() {
        context_log!(c, LOG_DEBUG, "Server requested a new token...");

        retry_limit_reached(c)?;
        c.n_retry += 1;

        context_flush_token(c);
        context_reset_for_refresh(c);
        context_restart(c);
        return Ok(false);
    }

    if status == 404 {
        let key = context_combine_key(c)
            .map_err(|e| context_log_errno!(c, LOG_ERR, e, "Failed to combine IMDS key"))?;
        cache_negative_entry(c, &key)?;
        return Err(context_log_synthetic!(
            c,
            LOG_ERR,
            Errno::ENOENT,
            "Key '{key}' not found."
        ));
    }

    if status >= 300 {
        return Err(context_log_synthetic!(
            c,
            LOG_ERR,
            Errno::EIO,
            "HTTP request for data finished with unexpected code {status}."
        ));
    }
    Ok(true)
}

fn context_validate_token(c: &mut Context) -> Result {
    let t = make_cstring(&c.token, MakeCStringMode::RefuseTrailingNul)
        .map_err(|e| context_log_errno!(c, LOG_ERR, e, "Failed to convert token into C string"))?;
    match std::str::from_utf8(t) {
        Ok(t) if !string_has_cc(t, "") => {
            c.token_string = Some(t.into());
            Ok(())
        }
        _ => Err(context_log_synthetic!(
            c,
            LOG_ERR,
            Errno::EINVAL,
            "Token not valid UTF-8 or contains control characters, refusing."
        )),
    }
}

fn context_save_token(c: &Context) -> Result {
    let Some(dir_fd) = &c.cache_dir_fd else {
        return Ok(());
    };

    // Half of the time it is valid, so that whoever takes it has ample time to use it.
    let until = usec_add(c.timestamp, c.refresh_usec / 2);
    let j = Builder::new()
        .string("token", c.token_string.as_deref())
        .unsigned("validUntilUSec", until)
        .build();
    let t = json::format(&j, FormatFlags::NEWLINE)
        .map_err(|e| context_log_errno!(c, LOG_ERR, e, "Failed to format JSON"))?;

    write_string_file_at(
        dir_fd.as_fd(),
        "token",
        &t,
        WriteStringFileFlags::CREATE
            | WriteStringFileFlags::ATOMIC
            | WriteStringFileFlags::MODE_0600,
    )
    .map_err(|e| context_log_errno!(c, LOG_ERR, e, "Failed to write token cache file"))
}

fn context_save_data(c: &mut Context) -> Result {
    let (Some(fd), Some(dir_fd), Some(name)) = (&c.cache_fd, &c.cache_dir_fd, &c.cache_filename)
    else {
        return Ok(());
    };
    link_tmpfile_at(
        fd.as_fd(),
        dir_fd.as_fd(),
        c.cache_temporary_filename.as_deref(),
        name,
        LinkTmpfileFlags::REPLACE,
    )
    .map_err(|e| context_log_errno!(c, LOG_ERR, e, "Failed to move cache file into place"))?;
    c.cache_fd = None;
    c.cache_temporary_filename = None;

    context_log!(c, LOG_DEBUG, "Cached data.");
    Ok(())
}

fn retry_or_fail(c: &mut Context) {
    match context_schedule_retry(c) {
        Ok(()) => (),
        Err(Errno::EUCLEAN) => context_fail_full(c, Errno::EUCLEAN, Some(VL_TIMEOUT)),
        Err(e) => context_fail(c, e),
    }
}

fn token_finished(c: &mut Context, status: i64) -> Result {
    context_validate_token_http_status(c, status)?;
    context_validate_token(c)?;
    context_log!(c, LOG_DEBUG, "Token successfully acquired.");
    context_save_token(c)?;
    context_acquire_data(c)
}

fn data_finished(c: &mut Context, status: i64) {
    match context_validate_data_http_status(c, status) {
        Err(Errno::ENOENT) => context_fail_full(c, Errno::ENOENT, Some(VL_KEY_NOT_FOUND)),
        Err(Errno::EUCLEAN) => context_fail_full(c, Errno::EUCLEAN, Some(VL_TIMEOUT)),
        Err(e) => context_fail(c, e),
        Ok(false) => (),
        Ok(true) => {
            context_log!(c, LOG_DEBUG, "Data download successful.");
            match context_save_data(c) {
                Ok(()) => context_success(c),
                Err(e) => context_fail(c, e),
            }
        }
    }
}

/// Curl is done with the token or the data, successful or not.
fn curl_on_finished(c: &mut Context, curl: &CurlEasy<Context>, result: CURLcode, is_token: bool) {
    match result {
        // This is good enough to remember the interface.
        CURLE_OK => drop(context_save_ifname(c)),
        // Our own function for the data was not content. We look at the status below, which might tell why.
        CURLE_WRITE_ERROR => (),
        CURLE_COULDNT_CONNECT
        | CURLE_OPERATION_TIMEDOUT
        | CURLE_GOT_NOTHING
        | CURLE_SEND_ERROR
        | CURLE_RECV_ERROR => {
            context_log!(
                c,
                LOG_INFO,
                "Connection error from curl: {}",
                curl_easy_strerror(result)
            );
            retry_or_fail(c);
            return;
        }
        _ => {
            let e = context_log_synthetic!(
                c,
                LOG_ERR,
                Errno::EHOSTDOWN,
                "Transfer failed: {}",
                curl_easy_strerror(result)
            );
            context_fail_full(c, e, Some(VL_COMMUNICATION_FAILURE));
            return;
        }
    }

    let status = match context_acquire_http_status(c, curl.response_code()) {
        Err(Errno::EADDRNOTAVAIL) => {
            context_fail_full(c, Errno::EADDRNOTAVAIL, Some(VL_NOT_AVAILABLE));
            return;
        }
        Err(e) => {
            context_fail(c, e);
            return;
        }
        Ok(None) => {
            retry_or_fail(c);
            return;
        }
        Ok(Some(status)) => status,
    };
    // From 300 on the transfer was aborted on purpose, which is reported below. Otherwise the failure was ours, and is
    // logged already.
    if result == CURLE_WRITE_ERROR && status < 300 {
        context_fail(c, Errno::ENOTRECOVERABLE);
        return;
    }

    if is_token {
        if let Err(e) = token_finished(c, status) {
            context_fail(c, e);
        }
    } else {
        data_finished(c, status);
    }
}

fn context_acquire_glue(c: &mut Context) -> Result<CurlGlue<Context>> {
    if let Some(glue) = &c.glue {
        return Ok(glue.clone());
    }
    let glue = curl_glue_new(c)
        .map_err(|e| context_log_errno!(c, LOG_ERR, e, "Failed to allocate curl glue"))?;
    Ok(c.glue.insert(glue).clone())
}

/// Whether to take what the server sends. If not, `curl_on_finished()` finds out why and deals with it.
fn wants_body(c: &mut Context, is_token: bool) -> bool {
    // We got a reply, so this is the right interface.
    let _ = context_save_ifname(c);

    let slot = if is_token {
        &c.slot_token
    } else {
        &c.slot_data
    };
    let status = slot
        .as_ref()
        .and_then(|slot| slot.with_easy(CurlEasy::response_code))
        .unwrap_or(Ok(0));
    matches!(context_acquire_http_status(c, status), Ok(Some(..300)))
}

fn data_write_callback(c: &mut Context, contents: &[u8]) -> bool {
    if !wants_body(c, false) {
        return false;
    }

    if c.data_size + contents.len() as u64 > DATA_SIZE_MAX {
        context_log!(c, LOG_ERR, "Data too large, refusing.");
        return false;
    }
    c.data_size += contents.len() as u64;

    if c.write_stdout {
        let _ = stdout().write_all(contents);
    } else {
        c.write_iovec.extend_from_slice(contents);
    }

    if let Some(fd) = &c.cache_fd
        && let Err(e) = loop_write(fd.as_fd(), contents)
    {
        context_log_errno!(c, LOG_ERR, e, "Failed to write data to cache");
        return false;
    }
    true
}

/// A new file for the data that is about to come, if there is a cache.
fn open_cache_file(c: &mut Context) -> Result {
    let (Some(dir_fd), Some(name), None) = (&c.cache_dir_fd, &c.cache_filename, &c.cache_fd) else {
        return Ok(());
    };
    let (fd, temporary) =
        open_tmpfile_linkable_at(dir_fd.as_fd(), name, OFlag::O_WRONLY | OFlag::O_CLOEXEC)
            .map_err(|e| {
                context_log_errno!(c, LOG_ERR, e, "Failed to create cache file '{name}'")
            })?;
    let r = fchmod(&fd, Mode::from_bits_truncate(0o600))
        .map_err(|e| context_log_errno!(c, LOG_ERR, e, "Failed to adjust cache node access mode"))
        .and_then(|()| {
            let timestamp = c.timestamp.to_ne_bytes();
            xsetxattr_full(fd.as_fd(), "", 0, "user.imds.timestamp", &timestamp, 0).map_err(|e| {
                context_log_errno!(c, LOG_ERR, e, "Failed to set timestamp xattr on '{name}'")
            })
        });
    c.cache_fd = Some(fd);
    c.cache_temporary_filename = temporary;
    r
}

/// Requests the data, unless we need a token first.
fn context_acquire_data(c: &mut Context) -> Result {
    if c.args.token_url.is_some() && c.token_string.is_none() {
        return Ok(());
    }

    let k = context_combine_key(c)
        .map_err(|e| context_log_errno!(c, LOG_ERR, e, "Failed to combine key"))?;
    context_log!(c, LOG_INFO, "Requesting data for key '{k}'.");

    open_cache_file(c)?;

    let glue = context_acquire_glue(c)?;

    let args = c.args.clone();
    let url = format!(
        "{}{k}{}",
        args.data_url.as_deref().unwrap_or_default(),
        args.data_url_suffix.as_deref().unwrap_or_default()
    );
    let mut easy = curl_glue_make(&url)
        .map_err(|e| context_log_errno!(c, LOG_ERR, e, "Failed to create CURL request for data"))?;

    let mut header = Vec::new();
    if let Some(token) = &c.token_string {
        header.push(format!(
            "{}: {token}",
            args.token_header_name.as_deref().unwrap_or_default()
        ));
    }
    header.extend_from_slice(&args.extra_header);

    let failed = |c: &Context, what: &str| {
        context_log_synthetic!(c, LOG_ERR, Errno::EIO, "Failed to set {what}")
    };
    if !header.is_empty() {
        easy.set_request_header(&header)
            .map_err(|_e| failed(c, "HTTP request header."))?;
    }
    easy.set_write_handler(Rc::new(data_write_callback))
        .map_err(|_e| failed(c, "CURL write function."))?;
    easy.set_sockopt_handler(Rc::new(setsockopt_callback))
        .map_err(|_e| failed(c, "CURL setsockopt function."))?;
    easy.setopt_long(CURLOPT_LOCALPORT, 1)
        .map_err(|_e| failed(c, "CURL setsockopt local port"))?;
    easy.setopt_long(CURLOPT_LOCALPORTRANGE, 1023)
        .map_err(|_e| failed(c, "CURL setsockopt local port range"))?;

    let slot = curl_glue_perform_async(
        c,
        &glue,
        easy,
        Rc::new(|c, curl, result| {
            curl_on_finished(c, curl, result, false);
            Ok(())
        }),
    )
    .map_err(|e| context_log_errno!(c, LOG_ERR, e, "Failed to add CURL request to glue"))?;
    let old = c.slot_data.replace(slot);
    curl_slot_unref(c, old);
    Ok(())
}

fn token_write_callback(c: &mut Context, contents: &[u8]) -> bool {
    if !wants_body(c, true) {
        return false;
    }
    if c.token.len() + contents.len() > TOKEN_SIZE_MAX {
        context_log!(c, LOG_ERR, "IMDS token too large.");
        return false;
    }
    c.token.extend_from_slice(contents);
    true
}

/// Requests a token, if one is needed and we have none.
fn context_acquire_token(c: &mut Context) -> Result {
    let args = c.args.clone();
    let Some(token_url) = args.token_url.as_ref().filter(|_| c.token_string.is_none()) else {
        return Ok(());
    };

    context_log!(c, LOG_INFO, "Requesting token.");

    let glue = context_acquire_glue(c)?;

    let mut easy = curl_glue_make(token_url).map_err(|e| {
        context_log_errno!(c, LOG_ERR, e, "Failed to create CURL request for API token")
    })?;

    let failed = |c: &Context, what: &str| {
        context_log_synthetic!(c, LOG_ERR, Errno::EIO, "Failed to set {what}")
    };
    if let Some(name) = &args.refresh_header_name {
        let ttl_header = format!("{name}: {}", c.refresh_usec.div_ceil(USEC_PER_SEC));
        easy.set_request_header(&[ttl_header])
            .map_err(|_e| failed(c, "HTTP request header."))?;
    }
    easy.setopt_str(CURLOPT_CUSTOMREQUEST, "PUT")
        .map_err(|_e| failed(c, "HTTP request method."))?;
    easy.set_write_handler(Rc::new(token_write_callback))
        .map_err(|_e| failed(c, "CURL write function."))?;
    easy.set_sockopt_handler(Rc::new(setsockopt_callback))
        .map_err(|_e| failed(c, "CURL setsockopt function."))?;

    let slot = curl_glue_perform_async(
        c,
        &glue,
        easy,
        Rc::new(|c, curl, result| {
            curl_on_finished(c, curl, result, true);
            Ok(())
        }),
    )
    .map_err(|e| context_log_errno!(c, LOG_ERR, e, "Failed to add CURL request to glue"))?;
    let old = c.slot_token.replace(slot);
    curl_slot_unref(c, old);
    Ok(())
}

/// Starts the request of a child over, or gives up on it. Returns the last error once all have failed.
fn child_failed(c: &mut Context, ifindex: i32, error_id: &str, e: Errno) {
    // These do not depend on the interface.
    let immediate = match error_id {
        VL_KEY_NOT_FOUND => Some(Errno::ENOENT),
        VL_WELL_KNOWN_KEY_UNSET => Some(Errno::ENODATA),
        VL_NOT_AVAILABLE => Some(Errno::EADDRNOTAVAIL),
        _ => None,
    };
    if let Some(e) = immediate {
        context_fail_full(c, e, Some(error_id));
        return;
    }

    let Some(cd) = c.child_data.remove(&ifindex) else {
        return;
    };
    cd.link.close(c);
    if cd.retry {
        context_log!(
            c,
            LOG_DEBUG,
            "Child for network interface {ifindex} was scheduled for immediate retry, executing now."
        );
        if let Err(e) = context_spawn_new_child(c, ifindex) {
            context_fail(c, e);
        }
        return;
    }

    if !c.child_data.is_empty() || c.wait {
        context_log!(
            c,
            LOG_DEBUG,
            "Pending children remaining, continuing to wait."
        );
        return;
    }

    context_log!(c, LOG_DEBUG, "Last child failed, propagating error.");
    let e = match error_id {
        VL_COMMUNICATION_FAILURE => Errno::EHOSTDOWN,
        VL_TIMEOUT => Errno::ETIMEDOUT,
        _ => e,
    };
    context_fail_full(c, e, Some(error_id));
}

#[derive(Default)]
struct GetReply {
    data: Vec<u8>,
    ifindex: i32,
}

/// A child has something to say.
fn vl_on_reply(c: &mut Context, ifindex: i32, link: &AttachedClient, reply: &Reply) {
    static TABLE: &[DispatchField<GetReply>] = dispatch_table! { GetReply;
        "data", VariantType::String, dispatch_unbase64, data, MANDATORY;
        "interface", _, dispatch_ifindex, ifindex, 0;
    };

    if !c
        .child_data
        .get(&ifindex)
        .is_some_and(|cd| cd.link.is_same(link))
    {
        return;
    }

    if let Some(error_id) = &reply.error_id {
        let e = error_to_errno(error_id, &reply.parameters);
        if e == Errno::EBADR {
            log_full_errno_field!(
                c.log_level(LOG_WARNING),
                e,
                "Varlink error from interface {ifindex}: {error_id}"
            );
        } else {
            context_log_errno!(c, LOG_WARNING, e, "Varlink error from interface {ifindex}");
        }
        child_failed(c, ifindex, error_id, e);
        return;
    }

    let mut d = GetReply {
        ifindex: c.ifindex,
        ..GetReply::default()
    };
    if let Err(e) = dispatch(
        &reply.parameters,
        TABLE,
        DispatchFlags::ALLOW_EXTENSIONS,
        &mut d,
    ) {
        let e = context_log_errno!(c, LOG_ERR, Errno::from(e), "Failed to decode reply data");
        context_fail(c, e);
        return;
    }
    c.write_iovec = d.data;
    c.ifindex = d.ifindex;

    if c.write_stdout {
        // SAFETY: standard output stays open.
        let output = unsafe { BorrowedFd::borrow_raw(libc::STDOUT_FILENO) };
        if let Err(e) = loop_write(output, &c.write_iovec) {
            let e = context_log_errno!(c, LOG_ERR, e, "Failed to output data");
            context_fail(c, e);
            return;
        }
    }

    context_success(c);
}

/// Loads the interface that was used the last time.
fn context_load_ifname(c: &mut Context) -> Result {
    let Some(d) = context_get_runtime_directory(c) else {
        return Ok(());
    };
    let dirfd = open_runtime_directory(c, &d)?;

    let ifname = match read_one_line_file_at(dirfd.as_fd(), "ifname") {
        Err(Errno::ENOENT) => return Ok(()),
        r => r.map_err(|e| {
            context_log_errno!(
                c,
                LOG_ERR,
                e,
                "Failed to load 'ifname' file from runtime directory"
            )
        })?,
    };
    if !ifname_valid(&ifname) {
        return Err(context_log_synthetic!(
            c,
            LOG_ERR,
            Errno::EINVAL,
            "Loaded interface name not valid, refusing: {ifname}"
        ));
    }

    match rtnl_resolve_interface(&mut c.rtnl, &ifname) {
        Ok(ifindex) => {
            c.ifindex = ifindex;
            log_debug!("Using previously pinned interface '{ifname}' (ifindex: {ifindex}).");
        }
        Err(e) => {
            let _ = unlinkat(&dirfd, "ifname", UnlinkatFlags::NoRemoveDir);
            context_log_errno!(
                c,
                LOG_ERR,
                e,
                "Failed to resolve saved interface name '{ifname}', assuming interface disappeared, ignoring"
            );
            c.ifindex = 0;
        }
    }
    Ok(())
}

/// The command line that makes a child use the same server as we.
fn child_command_line(program: &str, args: &Args) -> Vec<String> {
    let text = |s: &Option<String>| s.clone().unwrap_or_default();
    let address = |is_null: bool, s: String| if is_null { String::new() } else { s };
    let (ipv4, ipv6) = (args.address_ipv4, args.address_ipv6);
    let mut argv: Vec<String> = vec![program.into()];
    for (option, value) in [
        ("--vendor", text(&args.vendor)),
        ("--token-url", text(&args.token_url)),
        ("--refresh-header-name", text(&args.refresh_header_name)),
        ("--data-url", text(&args.data_url)),
        ("--data-url-suffix", text(&args.data_url_suffix)),
        ("--token-header-name", text(&args.token_header_name)),
        (
            "--address-ipv4",
            address(ipv4.is_unspecified(), ipv4.to_string()),
        ),
        (
            "--address-ipv6",
            address(ipv6.is_unspecified(), ipv6.to_string()),
        ),
    ] {
        argv.extend([option.into(), value]);
    }
    for h in &args.extra_header {
        argv.extend(["--extra-header".into(), h.clone()]);
    }
    for wk in IMDS_WELL_KNOWN_ALL {
        if let Some(key) = &args.well_known_key[wk as usize] {
            argv.push(format!("--well-known-key={}:{key}", wk.as_str()));
        }
    }
    argv
}

/// Has another process like this one try the request on that interface. It talks to us like we to our clients.
fn context_spawn_child(c: &mut Context, ifindex: i32) -> Result<AttachedClient> {
    context_log!(c, LOG_DEBUG, "Spawning child for interface '{ifindex}'.");

    let (p, _fd) = pin_callout_binary(const_concat!(LIBEXECDIR, "/systemd-imdsd"))
        .map_err(|e| context_log_errno!(c, LOG_ERR, e, "Failed to find imdsd binary"))?;
    let argv = child_command_line(&p, &c.args);
    if log_get_max_level() >= LOG_DEBUG {
        log_debug!(
            "About to fork off: {}",
            quote_command_line(&argv, ShellEscapeFlags::EMPTY)
        );
    }

    let vl = Varlink::connect_exec(&p, &argv).map_err(|e| {
        context_log_errno!(
            c,
            LOG_ERR,
            e,
            "Failed to fork off imdsd binary for interface {ifindex}"
        )
    })?;
    let link = AttachedClient::attach(
        c,
        vl,
        0,
        Rc::new(move |c, link, reply| vl_on_reply(c, ifindex, link, &reply)),
    )
    .map_err(|e| {
        context_log_errno!(
            c,
            LOG_ERR,
            e,
            "Failed to attach Varlink connection to event loop"
        )
    })?;

    let parameters = Builder::new()
        .string_non_empty("key", c.key.as_deref())
        .enumeration_non_empty("wellKnown", c.well_known.map(ImdsWellKnown::as_str))
        .integer("interface", ifindex)
        .integer("refreshUSec", c.refresh_usec.cast_signed())
        .boolean("cache", c.cache)
        // Null turns the mark off.
        .pair("firewallMark", c.fwmark.map_or(Value::NULL, Value::from))
        .build();
    let r = link
        .varlink()
        .invoke("io.systemd.InstanceMetadata.Get", parameters);
    if let Err(e) = r {
        link.close(c);
        return Err(context_log_errno!(
            c,
            LOG_ERR,
            e,
            "Failed to issue Get() command to Varlink child"
        ));
    }
    Ok(link)
}

fn context_spawn_new_child(c: &mut Context, ifindex: i32) -> Result {
    let link = context_spawn_child(c, ifindex)?;
    let cd = ChildData { link, retry: false };
    c.child_data.insert(ifindex, cd);
    Ok(())
}

/// An interface has an address, so it is worth to try the request there, for the first time or once more.
fn on_address_change(c: &mut Context, m: &mut Message) -> Result {
    let ifindex = match m.addr_get_ifindex() {
        Ok(ifindex) => ifindex,
        Err(e) => {
            context_log_errno!(
                c,
                LOG_WARNING,
                e,
                "rtnl: could not get ifindex from message, ignoring"
            );
            return Ok(());
        }
    };
    if ifindex <= 0 {
        context_log!(
            c,
            LOG_WARNING,
            "rtnl: received address message with invalid ifindex {ifindex}, ignoring."
        );
        return Ok(());
    }

    const LOOPBACK_IFINDEX: i32 = 1;
    if ifindex == LOOPBACK_IFINDEX {
        context_log!(c, LOG_DEBUG, "Ignoring loopback device.");
        return Ok(());
    }

    if !c.has_key() {
        return Ok(());
    }

    if let Some(existing) = c.child_data.get_mut(&ifindex) {
        existing.retry = true;
        context_log!(
            c,
            LOG_DEBUG,
            "Child for network interface {ifindex} already spawned off, scheduling for immediate retry."
        );
        return Ok(());
    }

    context_spawn_new_child(c, ifindex)
}

fn context_acquire_rtnl_with_match(c: &mut Context) -> Result<EventNetlink<Context>> {
    let rtnl = match (&c.rtnl_event, &c.rtnl) {
        (Some(rtnl), _) => rtnl.clone(),
        (None, rtnl) => {
            // There may be a connection already that was used to resolve the name of an interface.
            let nl = match rtnl {
                Some(nl) => nl.clone(),
                None => Netlink::open().map_err(|e| {
                    context_log_errno!(c, LOG_ERR, e, "Failed to connect to netlink")
                })?,
            };
            c.rtnl = Some(nl.clone());
            let rtnl = EventNetlink::new(nl);
            rtnl.attach_event(c, 0).map_err(|e| {
                context_log_errno!(
                    c,
                    LOG_ERR,
                    e,
                    "Failed to attach netlink socket to event loop"
                )
            })?;
            c.rtnl_event.insert(rtnl).clone()
        }
    };

    if c.address_change_slot.is_none() {
        let slot = rtnl
            .add_match(
                RTM_NEWADDR,
                Rc::new(|c, m| on_address_change(c, m).map(|()| false)),
                "newaddr",
            )
            .map_err(|e| {
                context_log_errno!(c, LOG_ERR, e, "Failed to subscribe to RTM_NEWADDR events")
            })?;
        c.address_change_slot = Some(slot);
    }
    Ok(rtnl)
}

/// We do not know on which interface the server is, so try all of them at once.
fn context_spawn_children(c: &mut Context) -> Result {
    let rtnl = context_acquire_rtnl_with_match(c)?;
    let mut req = Message::new_addr(&rtnl, RTM_GETADDR, 0, libc::AF_UNSPEC)?;
    req.set_request_dump(true)?;
    for mut i in rtnl.call_dump(&mut req, 0)? {
        on_address_change(c, &mut i)?;
    }
    Ok(())
}

/// Whether we know enough about the server.
fn imds_configured(args: &Args, level: i32) -> Result {
    let what = if args.endpoint_source.is_none() {
        "No IMDS endpoint information provided or detected, cannot operate."
    } else if args.data_url.is_none() {
        "No data base URL provided."
    } else if args.token_url.is_some() != args.token_header_name.is_some() {
        "Incomplete token parameters configured for endpoint."
    } else {
        return Ok(());
    };
    Err(log_full_synthetic!(level, Errno::EOPNOTSUPP, "{what}"))
}

fn on_overall_timeout(c: &mut Context) {
    let e = context_log_synthetic!(c, LOG_ERR, Errno::ETIMEDOUT, "Overall timeout reached.");
    context_fail_full(c, e, Some(VL_TIMEOUT));
}

fn context_start_overall_timeout(c: &mut Context, usec: Usec) -> Result {
    reset_time_relative(
        &mut c.daemon.event,
        &mut c.overall_timeout_source,
        usec,
        on_overall_timeout,
        "imds-overall-timeout",
    )
    .map_err(|e| context_log_errno!(c, LOG_ERR, e, "Failed to reset retry timer event source"))
}

/// Requests what we do not have in the cache, ourselves or by way of children. Returns what the cache says.
fn context_start(c: &mut Context) -> Result<CacheResult> {
    if c.ifindex <= 0 {
        context_spawn_children(c)?;
        context_start_overall_timeout(c, INDIRECT_OVERALL_TIMEOUT_USEC)?;
        return Ok(CacheResult::Miss);
    }

    let r = context_process_cache(c)?;
    if !matches!(r, CacheResult::Hit | CacheResult::KeyNotFound) {
        context_acquire_token(c)?;
        context_acquire_data(c)?;
        context_start_overall_timeout(c, DIRECT_OVERALL_TIMEOUT_USEC)?;
    }
    Ok(r)
}

/// `context_done()` for what does not go away on its own.
fn context_done(c: &mut Context) {
    context_reset_full(c);
    if let Some(rtnl) = c.rtnl_event.take() {
        rtnl.detach_event(c);
    }
}

fn process_request(c: &mut Context) -> Result<i32> {
    context_new_request(c);
    c.well_known = c.args.well_known;
    c.key.clone_from(&c.args.clone().key);

    match &c.args.clone().ifname {
        Some(ifname) => c.ifindex = rtnl_resolve_interface_or_warn(&mut c.rtnl, ifname)?,
        None => context_load_ifname(c)?,
    }

    match context_start(c)? {
        CacheResult::Hit => Ok(0),
        CacheResult::KeyNotFound => Err(context_log_synthetic!(
            c,
            LOG_ERR,
            Errno::ENOENT,
            "Cache reports: key not found"
        )),
        _ => event_loop(c),
    }
}

/// A single request, from the command line.
fn cmdline_run(args: Args) -> Result<i32> {
    match imds_configured(&args, LOG_INFO) {
        Err(Errno::EOPNOTSUPP) => return Ok(EXIT_NOTCONFIGURED),
        r => r?,
    }

    if args.setup_network {
        let r = setup_network(&args);
        let s = setup_address_rrs(&args);
        return r.and(s).map(|()| 0);
    }

    let daemon = Daemon::new().map_err(|e| log_error_errno!(e, "Failed to allocate event loop"))?;
    let mut c = Context::new(args, daemon);
    c.write_stdout = true;
    let r = process_request(&mut c);
    context_done(&mut c);
    r
}

fn context_acquire_system_bus(c: &mut Context) -> Result {
    if c.system_bus.is_none() {
        let bus = Bus::open_system()?;
        bus_attach_event(c, &bus, 0)?;
        c.system_bus = Some(bus);
    }
    Ok(())
}

#[derive(Default)]
struct GetParameters {
    well_known: Option<ImdsWellKnown>,
    key: Option<String>,
    ifindex: i32,
    refresh_usec: u64,
    fwmark: Option<u32>,
    cache: bool,
    wait: bool,
}

/// Every number is a mark, so null means that there is none.
fn dispatch_fwmark(
    name: &str,
    v: &Value,
    flags: DispatchFlags,
    fwmark: &mut Option<u32>,
) -> Result {
    if v.is_null() {
        *fwmark = None;
        return Ok(());
    }
    let mut mark = 0;
    dispatch_uint32(name, v, flags, &mut mark)?;
    *fwmark = Some(mark);
    Ok(())
}

fn dispatch_well_known(
    name: &str,
    v: &Value,
    flags: DispatchFlags,
    wk: &mut Option<ImdsWellKnown>,
) -> Result {
    dispatch_enum(name, v, flags, wk, ImdsWellKnown::from_string)
}

fn vl_method_get(
    c: &mut Context,
    link: &VarlinkLink<Context>,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    static TABLE: &[DispatchField<GetParameters>] = dispatch_table! { GetParameters;
        "wellKnown", VariantType::String, dispatch_well_known, well_known, 0;
        "key", VariantType::String, dispatch_string, key, 0;
        "interface", _, dispatch_ifindex, ifindex, 0;
        "refreshUSec", _, dispatch_uint64, refresh_usec, 0;
        "firewallMark", _, dispatch_fwmark, fwmark, 0;
        "cache", VariantType::Boolean, dispatch_bool, cache, 0;
        "wait", VariantType::Boolean, dispatch_bool, wait, 0;
        "allowInteractiveAuthentication", VariantType::Boolean;
    };

    context_new_request(c);

    let mut p = GetParameters {
        refresh_usec: c.refresh_usec,
        fwmark: c.fwmark,
        cache: c.cache,
        wait: c.wait,
        ..GetParameters::default()
    };
    link.dispatch(parameters, TABLE, &mut p)?;
    if let Some(key) = &p.key {
        if !imds_key_is_valid(key) || !p.well_known.get_or_insert(ImdsWellKnown::Base).can_suffix()
        {
            return link.error_invalid_parameter_name("key");
        }
    } else if p.well_known.is_none() {
        return link.error_invalid_parameter_name("key");
    }
    c.well_known = p.well_known;
    c.key = p.key;
    c.ifindex = p.ifindex;
    c.refresh_usec = p.refresh_usec.max(REFRESH_USEC_MIN);
    c.fwmark = p.fwmark;
    c.cache = p.cache;
    c.wait = p.wait;

    let peer_uid = link.peer_uid()?;
    if peer_uid != 0 && peer_uid != getuid().as_raw() {
        context_acquire_system_bus(c)?;

        let mut l = Vec::new();
        if let Some(wk) = c.well_known {
            l.push(("wellKnown", wk.as_str()));
        }
        let key = c.key.clone();
        if let Some(key) = &key {
            l.push(("key", key.as_str()));
        }
        let bus = c.system_bus.clone();
        if !varlink_verify_polkit_async(c, link, bus.as_ref(), "io.systemd.imds.get", &l)? {
            return Ok(());
        }
    }

    if imds_configured(&c.args, LOG_DEBUG).is_err() {
        return link.error(VL_NOT_SUPPORTED, Value::NULL);
    }

    // From here on the request is under way, and has to end with success or failure.
    c.current_link = Some(link.clone());
    match get(c) {
        // The error went to the client already.
        Err((e, true)) => Err(e),
        Err((e, false)) => {
            context_fail(c, e);
            Err(e)
        }
        Ok(()) => Ok(()),
    }
}

/// The second half of the method. An error comes with whether the client knows it.
fn get(c: &mut Context) -> std::result::Result<(), (Errno, bool)> {
    if c.ifindex <= 0 {
        context_load_ifname(c).map_err(|e| (e, false))?;
    }

    let k = match context_combine_key(c) {
        Err(Errno::ENODATA) => {
            context_fail_full(c, Errno::ENODATA, Some(VL_WELL_KNOWN_KEY_UNSET));
            return Err((Errno::ENODATA, true));
        }
        r => r.map_err(|e| (e, false))?,
    };
    context_log!(c, LOG_DEBUG, "Will request '{k}' now.");

    match context_start(c).map_err(|e| (e, false))? {
        CacheResult::Hit => context_success(c),
        CacheResult::KeyNotFound => return Err((context_fail_cached_key_not_found(c), true)),
        _ => context_log!(c, LOG_DEBUG, "Incoming method call is now pending"),
    }
    Ok(())
}

fn vl_method_get_vendor_info(
    c: &mut Context,
    link: &VarlinkLink<Context>,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    link.dispatch_empty(parameters)?;

    // This is no secret, so polkit is not asked.
    let args = &c.args;
    if imds_configured(args, LOG_DEBUG).is_err() {
        return link.error(VL_NOT_SUPPORTED, Value::NULL);
    }

    let mut wkj = Builder::new();
    for wk in IMDS_WELL_KNOWN_ALL {
        if let Some(key) = &args.well_known_key[wk as usize] {
            wkj = wkj.string(wk.as_str(), key.as_str());
        }
    }
    let mut reply = Builder::new()
        .string_non_empty("vendor", args.vendor.as_deref())
        .string_non_empty("tokenUrl", args.token_url.as_deref())
        .string_non_empty("refreshHeaderName", args.refresh_header_name.as_deref())
        .string_non_empty("dataUrl", args.data_url.as_deref())
        .string_non_empty("dataUrlSuffix", args.data_url_suffix.as_deref())
        .string_non_empty("tokenHeaderName", args.token_header_name.as_deref())
        .strv_non_empty("extraHeader", &args.extra_header);
    if !args.address_ipv4.is_unspecified() {
        reply = reply.byte_array("addressIPv4", &args.address_ipv4.octets());
    }
    if !args.address_ipv6.is_unspecified() {
        reply = reply.byte_array("addressIPv6", &args.address_ipv6.octets());
    }
    link.reply(reply.non_empty("wellKnown", wkj.build()).build())
}

fn vl_server(args: Args) -> Result<i32> {
    let server: VarlinkServer<Context> = varlink_server_new(ServerFlags::INHERIT_USERDATA);
    server
        .add_interface(&VL_INTERFACE_IO_SYSTEMD_INSTANCE_METADATA)
        .map_err(|e| log_error_errno!(e, "Failed to add Varlink interface"))?;
    server
        .bind_method_many(&[
            ("io.systemd.InstanceMetadata.Get", vl_method_get),
            (
                "io.systemd.InstanceMetadata.GetVendorInfo",
                vl_method_get_vendor_info,
            ),
        ])
        .map_err(|e| log_error_errno!(e, "Failed to bind Varlink methods"))?;

    let failed = |e| log_error_errno!(e, "Failed to run Varlink event loop");
    let mut c = Context::new(args, Daemon::new().map_err(failed)?);
    let r = varlink_server_loop_auto(&mut c, server).map_err(failed);
    context_done(&mut c);
    r.map(|()| 0)
}

fn run(argv: Vec<OsString>) -> Result<i32> {
    log_setup();

    let Some(mut args) = parse_argv(argv)? else {
        return Ok(0);
    };

    dlopen_curl(LOG_DEBUG)?;

    environment_server_info(&mut args)?;
    parse_proc_cmdline(&mut args);
    credential_server_info(&mut args);
    smbios_server_info(&mut args)?;

    if args.varlink {
        vl_server(args)
    } else {
        cmdline_run(args)
    }
}

fn main() -> ExitCode {
    main_function_with_positive_failure(run)
}
