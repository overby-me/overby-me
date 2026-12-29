//! The types of `sd-bus*.h`, `bus-internal.h`, `bus-message.h`, `bus-creds.h` and `bus-match.h`.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::ffi::{CStr, c_char, c_int, c_uint, c_void};
use std::hash::{Hash, Hasher};
use std::ptr;
use std::sync::Mutex;

use sd_basic::runtime_scope::RuntimeScope;
use sd_basic::time::Usec;

use super::util::{Owned, cs};
pub(super) use crate::sd_event::{sd_event, sd_event_source};
use crate::sd_id128::sd_id128_t;

pub type sd_bus_message_handler_t = Option<
    unsafe extern "C" fn(
        m: *mut sd_bus_message,
        userdata: *mut c_void,
        reterr_error: *mut sd_bus_error,
    ) -> c_int,
>;
pub type sd_bus_property_get_t = Option<
    unsafe extern "C" fn(
        bus: *mut sd_bus,
        path: *const c_char,
        interface: *const c_char,
        property: *const c_char,
        reply: *mut sd_bus_message,
        userdata: *mut c_void,
        reterr_error: *mut sd_bus_error,
    ) -> c_int,
>;
pub type sd_bus_property_set_t = sd_bus_property_get_t;
pub type sd_bus_object_find_t = Option<
    unsafe extern "C" fn(
        bus: *mut sd_bus,
        path: *const c_char,
        interface: *const c_char,
        userdata: *mut c_void,
        ret_found: *mut *mut c_void,
        reterr_error: *mut sd_bus_error,
    ) -> c_int,
>;
pub type sd_bus_node_enumerator_t = Option<
    unsafe extern "C" fn(
        bus: *mut sd_bus,
        prefix: *const c_char,
        userdata: *mut c_void,
        ret_nodes: *mut *mut *mut c_char,
        reterr_error: *mut sd_bus_error,
    ) -> c_int,
>;
pub type sd_bus_track_handler_t =
    Option<unsafe extern "C" fn(track: *mut sd_bus_track, userdata: *mut c_void) -> c_int>;
pub type sd_bus_destroy_t = Option<unsafe extern "C" fn(userdata: *mut c_void)>;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct sd_bus_error {
    pub name: *const c_char,
    pub message: *const c_char,
    /// 0: both are constants. Positive: both are from `malloc()`. Negative: both belong to somebody else.
    pub _need_free: c_int,
}

impl sd_bus_error {
    pub(super) const NULL: Self = Self {
        name: ptr::null(),
        message: ptr::null(),
        _need_free: 0,
    };

    pub(super) const fn constant(name: &'static CStr, message: &'static CStr) -> Self {
        Self {
            name: name.as_ptr(),
            message: message.as_ptr(),
            _need_free: 0,
        }
    }
}

#[repr(C)]
pub struct sd_bus_error_map {
    pub name: *const c_char,
    pub code: c_int,
}

// sd-bus-protocol.h

pub(super) const SD_BUS_MESSAGE_METHOD_CALL: u8 = 1;
pub(super) const SD_BUS_MESSAGE_METHOD_RETURN: u8 = 2;
pub(super) const SD_BUS_MESSAGE_METHOD_ERROR: u8 = 3;
pub(super) const SD_BUS_MESSAGE_SIGNAL: u8 = 4;
pub(super) const SD_BUS_MESSAGE_TYPE_INVALID: u8 = 0;
pub(super) const SD_BUS_MESSAGE_TYPE_MAX: u8 = 5;

pub(super) const SD_BUS_MAXIMUM_SIGNATURE_LENGTH: usize = 255;

pub(super) const SD_BUS_NAME_REPLACE_EXISTING: u64 = 1 << 0;
pub(super) const SD_BUS_NAME_ALLOW_REPLACEMENT: u64 = 1 << 1;
pub(super) const SD_BUS_NAME_QUEUE: u64 = 1 << 2;

pub(super) const SD_BUS_MESSAGE_DUMP_WITH_HEADER: u64 = 1 << 0;
pub(super) const SD_BUS_MESSAGE_DUMP_SUBTREE_ONLY: u64 = 1 << 1;

// bus-protocol.h

#[cfg(target_endian = "little")]
pub(super) const BUS_NATIVE_ENDIAN: u8 = b'l';
#[cfg(target_endian = "big")]
pub(super) const BUS_NATIVE_ENDIAN: u8 = b'B';

pub(super) const BUS_MESSAGE_NO_REPLY_EXPECTED: u8 = 1 << 0;
pub(super) const BUS_MESSAGE_NO_AUTO_START: u8 = 1 << 1;
pub(super) const BUS_MESSAGE_ALLOW_INTERACTIVE_AUTHORIZATION: u8 = 1 << 2;

pub(super) const BUS_MESSAGE_HEADER_INVALID: u8 = 0;
pub(super) const BUS_MESSAGE_HEADER_PATH: u8 = 1;
pub(super) const BUS_MESSAGE_HEADER_INTERFACE: u8 = 2;
pub(super) const BUS_MESSAGE_HEADER_MEMBER: u8 = 3;
pub(super) const BUS_MESSAGE_HEADER_ERROR_NAME: u8 = 4;
pub(super) const BUS_MESSAGE_HEADER_REPLY_SERIAL: u8 = 5;
pub(super) const BUS_MESSAGE_HEADER_DESTINATION: u8 = 6;
pub(super) const BUS_MESSAGE_HEADER_SENDER: u8 = 7;
pub(super) const BUS_MESSAGE_HEADER_SIGNATURE: u8 = 8;
pub(super) const BUS_MESSAGE_HEADER_UNIX_FDS: u8 = 9;

// sd-bus-vtable.h

pub(super) const SD_BUS_VTABLE_START: u8 = b'<';
pub(super) const SD_BUS_VTABLE_END: u8 = b'>';
pub(super) const SD_BUS_VTABLE_METHOD: u8 = b'M';
pub(super) const SD_BUS_VTABLE_SIGNAL: u8 = b'S';
pub(super) const SD_BUS_VTABLE_PROPERTY: u8 = b'P';
pub(super) const SD_BUS_VTABLE_WRITABLE_PROPERTY: u8 = b'W';

pub(super) const SD_BUS_VTABLE_DEPRECATED: u64 = 1 << 0;
pub(super) const SD_BUS_VTABLE_HIDDEN: u64 = 1 << 1;
pub(super) const SD_BUS_VTABLE_UNPRIVILEGED: u64 = 1 << 2;
pub(super) const SD_BUS_VTABLE_METHOD_NO_REPLY: u64 = 1 << 3;
pub(super) const SD_BUS_VTABLE_PROPERTY_CONST: u64 = 1 << 4;
pub(super) const SD_BUS_VTABLE_PROPERTY_EMITS_CHANGE: u64 = 1 << 5;
pub(super) const SD_BUS_VTABLE_PROPERTY_EMITS_INVALIDATION: u64 = 1 << 6;
pub(super) const SD_BUS_VTABLE_PROPERTY_EXPLICIT: u64 = 1 << 7;
pub(super) const SD_BUS_VTABLE_SENSITIVE: u64 = 1 << 8;
pub(super) const SD_BUS_VTABLE_ABSOLUTE_OFFSET: u64 = 1 << 9;
pub(super) const SD_BUS_VTABLE_CAPABILITY_MASK: u64 = 0xFFFF << 40;

pub(super) const SD_BUS_VTABLE_PARAM_NAMES: u64 = 1 << 0;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct VtableStart {
    pub element_size: usize,
    pub features: u64,
    pub vtable_format_reference: *const c_uint,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct VtableMethod {
    pub member: *const c_char,
    pub signature: *const c_char,
    pub result: *const c_char,
    pub handler: sd_bus_message_handler_t,
    pub offset: usize,
    pub names: *const c_char,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct VtableSignal {
    pub member: *const c_char,
    pub signature: *const c_char,
    pub names: *const c_char,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct VtableProperty {
    pub member: *const c_char,
    pub signature: *const c_char,
    pub get: sd_bus_property_get_t,
    pub set: sd_bus_property_set_t,
    pub offset: usize,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub union VtableEntry {
    pub start: VtableStart,
    pub method: VtableMethod,
    pub signal: VtableSignal,
    pub property: VtableProperty,
}

/// Elements in a program may be shorter than this: the first one says how long they are.
#[repr(C)]
pub struct sd_bus_vtable {
    /// `uint8_t type:8; uint64_t flags:56;`
    type_and_flags: u64,
    pub x: VtableEntry,
}

impl sd_bus_vtable {
    pub(super) unsafe fn type_(v: *const Self) -> u8 {
        if cfg!(target_endian = "little") {
            (*v).type_and_flags as u8
        } else {
            ((*v).type_and_flags >> 56) as u8
        }
    }

    pub(super) unsafe fn flags(v: *const Self) -> u64 {
        if cfg!(target_endian = "little") {
            (*v).type_and_flags >> 8
        } else {
            (*v).type_and_flags << 8 >> 8
        }
    }
}

// bus-internal.h

pub(super) const BUS_DEFAULT_TIMEOUT: Usec = 25 * 1_000_000;
/// More than for method calls, since early at boot the random number generator may still be waiting for entropy.
pub(super) const BUS_AUTH_TIMEOUT: Usec = 90 * 1_000_000;

pub(super) const BUS_WQUEUE_MAX: usize = 384 * 1024;
pub(super) const BUS_RQUEUE_MAX: usize = 384 * 1024;

pub(super) const BUS_MESSAGE_SIZE_MAX: usize = 128 * 1024 * 1024;
pub(super) const BUS_AUTH_SIZE_MAX: usize = 64 * 1024;
pub(super) const BUS_CONTAINER_DEPTH: usize = 128;
pub(super) const BUS_ARRAY_MAX_SIZE: u32 = 67_108_864;
pub(super) const BUS_FDS_MAX: usize = 1024;
pub(super) const BUS_EXEC_ARGV_MAX: usize = 256;

pub(super) struct BusReplyCallback {
    pub callback: sd_bus_message_handler_t,
    /// Relative until the state is `BUS_HELLO`, and absolute from then on.
    pub timeout_usec: Usec,
    pub cookie: u64,
    /// The place in the order in which the calls were made.
    pub seqnum: u64,
}

pub(super) struct BusFilterCallback {
    pub callback: sd_bus_message_handler_t,
    pub last_iteration: c_uint,
}

pub(super) struct BusMatchCallback {
    pub callback: sd_bus_message_handler_t,
    pub install_callback: sd_bus_message_handler_t,
    /// The call of `AddMatch()`.
    pub install_slot: *mut sd_bus_slot,
    pub last_iteration: c_uint,
    /// Messages that arrived in this iteration or before are not for this match, since a match does not apply to what came earlier.
    pub after: u64,
    pub match_string: *mut c_char,
    pub match_node: *mut BusMatchNode,
}

/// An object, a fallback, an enumerator, an object manager or a vtable.
pub(super) struct BusNodeCallback {
    pub node: *mut BusNode,
    pub is_fallback: bool,
    pub last_iteration: c_uint,
    pub callback: sd_bus_message_handler_t,
    pub enumerator: sd_bus_node_enumerator_t,
    pub interface: *mut c_char,
    pub vtable: *const sd_bus_vtable,
    pub find: sd_bus_object_find_t,
}

impl BusNodeCallback {
    pub(super) const NONE: Self = Self {
        node: ptr::null_mut(),
        is_fallback: false,
        last_iteration: 0,
        callback: None,
        enumerator: None,
        interface: ptr::null_mut(),
        vtable: ptr::null(),
        find: None,
    };
}

pub(super) struct BusNode {
    pub path: *mut c_char,
    pub parent: *mut BusNode,
    pub child: *mut BusNode,
    pub siblings_next: *mut BusNode,
    pub siblings_prev: *mut BusNode,

    /// Lists of slots, linked with `callbacks_next`. Whatever was added last is first.
    pub callbacks: *mut sd_bus_slot,
    pub vtables: *mut sd_bus_slot,
    pub enumerators: *mut sd_bus_slot,
    pub object_managers: *mut sd_bus_slot,
}

/// Compared by what the strings say. The pointers are those of the node, the slot and the program's vtable.
#[derive(Clone, Copy)]
pub(super) struct MemberKey {
    pub path: *const c_char,
    pub interface: *const c_char,
    pub member: *const c_char,
}

impl MemberKey {
    fn strings(&self) -> [&[u8]; 3] {
        // SAFETY: whoever makes a key keeps the strings as long as it is in use.
        unsafe { [cs(self.path), cs(self.interface), cs(self.member)] }
    }
}

impl PartialEq for MemberKey {
    fn eq(&self, other: &Self) -> bool {
        self.strings() == other.strings()
    }
}

impl Eq for MemberKey {}

impl Hash for MemberKey {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.strings().hash(state);
    }
}

#[derive(Clone, Copy)]
pub(super) struct BusVTableMember {
    pub parent: *mut sd_bus_slot,
    pub last_iteration: c_uint,
    pub vtable: *const sd_bus_vtable,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum BusSlotType {
    ReplyCallback,
    FilterCallback,
    MatchCallback,
    NodeCallback,
    NodeEnumerator,
    NodeVtable,
    NodeObjectManager,
    /// Not part of a bus any more.
    Invalid,
}

pub struct sd_bus_slot {
    pub(super) n_ref: c_uint,
    pub(super) type_: BusSlotType,
    /// Slots that do not float keep the bus allocated. Floating ones belong to the bus, which has the reference to them, and are
    /// disconnected when it is destroyed.
    pub(super) floating: bool,
    pub(super) match_added: bool,
    pub(super) bus: *mut sd_bus,
    pub(super) userdata: *mut c_void,
    pub(super) destroy_callback: sd_bus_destroy_t,
    pub(super) description: *mut c_char,
    pub(super) slots_next: *mut sd_bus_slot,
    pub(super) slots_prev: *mut sd_bus_slot,
    /// The filters of the bus, or one of the lists of a node.
    pub(super) callbacks_next: *mut sd_bus_slot,
    pub(super) callbacks_prev: *mut sd_bus_slot,

    // Which of these is in use depends on the type.
    pub(super) reply_callback: BusReplyCallback,
    pub(super) filter_callback: BusFilterCallback,
    pub(super) match_callback: BusMatchCallback,
    pub(super) node_callback: BusNodeCallback,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum BusState {
    Unset,
    WatchBind,
    Opening,
    Authenticating,
    Hello,
    Running,
    Closing,
    Closed,
}

impl BusState {
    pub(super) fn is_open(self) -> bool {
        self > Self::Unset && self < Self::Closing
    }

    pub(super) const fn as_str(self) -> &'static str {
        match self {
            Self::Unset => "UNSET",
            Self::WatchBind => "WATCH_BIND",
            Self::Opening => "OPENING",
            Self::Authenticating => "AUTHENTICATING",
            Self::Hello => "HELLO",
            Self::Running => "RUNNING",
            Self::Closing => "CLOSING",
            Self::Closed => "CLOSED",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum BusAuth {
    Invalid,
    External,
    Anonymous,
}

/// An address of any family. It has room for a path that is too long for `sockaddr_un`, as `union sockaddr_union`.
#[repr(C, align(8))]
#[derive(Clone, Copy)]
pub(super) struct SockAddr {
    pub storage: libc::sockaddr_storage,
}

impl SockAddr {
    pub(super) const fn zeroed() -> Self {
        // SAFETY: there is an address of zeros, one with family AF_UNSPEC.
        unsafe { std::mem::zeroed() }
    }

    pub(super) fn family(&self) -> c_int {
        self.storage.ss_family.into()
    }
}

pub struct sd_bus {
    pub(super) n_ref: c_uint,

    pub(super) state: BusState,
    pub(super) input_fd: c_int,
    pub(super) output_fd: c_int,
    pub(super) inotify_fd: c_int,
    pub(super) exit_code: c_int,
    pub(super) message_version: u8,

    pub(super) can_fds: bool,
    pub(super) bus_client: bool,
    pub(super) ucred_valid: bool,
    pub(super) is_server: bool,
    pub(super) anonymous_auth: bool,
    pub(super) prefer_readv: bool,
    pub(super) prefer_writev: bool,
    pub(super) match_callbacks_modified: bool,
    pub(super) filter_callbacks_modified: bool,
    pub(super) nodes_modified: bool,
    pub(super) trusted: bool,
    pub(super) allow_interactive_authorization: bool,
    pub(super) exit_on_disconnect: bool,
    pub(super) exited: bool,
    pub(super) exit_triggered: bool,
    pub(super) is_local: bool,
    pub(super) watch_bind: bool,
    pub(super) is_monitor: bool,
    pub(super) accept_fd: bool,
    pub(super) attach_timestamp: bool,
    pub(super) connected_signal: bool,
    pub(super) close_on_exit: bool,

    pub(super) runtime_scope: Option<RuntimeScope>,

    pub(super) rbuffer: *mut u8,
    pub(super) rbuffer_size: usize,

    pub(super) rqueue: VecDeque<*mut sd_bus_message>,
    pub(super) wqueue: VecDeque<*mut sd_bus_message>,
    /// How much of the first message in `wqueue` was written.
    pub(super) windex: usize,

    pub(super) cookie: u64,
    pub(super) read_counter: u64,

    pub(super) unique_name: *mut c_char,

    pub(super) match_callbacks: BusMatchNode,
    /// Timeout and place in the order of the calls. The next one to expire is first.
    pub(super) reply_callbacks_prioq: BTreeSet<(Usec, u64)>,
    /// By cookie.
    pub(super) reply_callbacks: HashMap<u64, *mut sd_bus_slot>,
    /// By their place in the order of the calls.
    pub(super) reply_callbacks_order: BTreeMap<u64, *mut sd_bus_slot>,
    pub(super) reply_seqnum: u64,
    /// Linked with `callbacks_next`.
    pub(super) filter_callbacks: *mut sd_bus_slot,

    /// By path.
    pub(super) nodes: HashMap<Box<CStr>, *mut BusNode>,
    pub(super) vtable_methods: HashMap<MemberKey, BusVTableMember>,
    pub(super) vtable_properties: HashMap<MemberKey, BusVTableMember>,

    pub(super) sockaddr: SockAddr,
    pub(super) sockaddr_size: libc::socklen_t,

    pub(super) nspid: libc::pid_t,
    pub(super) machine: *mut c_char,

    pub(super) server_id: sd_id128_t,

    pub(super) address: *mut c_char,
    pub(super) address_index: usize,

    pub(super) connect_as_uid: libc::uid_t,
    pub(super) connect_as_gid: libc::gid_t,

    pub(super) last_connect_error: c_int,

    pub(super) auth: BusAuth,
    pub(super) auth_index: usize,
    pub(super) auth_iovec: [libc::iovec; 3],
    pub(super) auth_rbegin: usize,
    pub(super) auth_buffer: *mut c_char,
    pub(super) auth_timeout: Usec,

    pub(super) ucred: libc::ucred,
    pub(super) label: *mut c_char,
    /// `None` if they are not known.
    pub(super) groups: Option<Vec<libc::gid_t>>,
    pub(super) sockaddr_peer: SockAddr,
    pub(super) sockaddr_size_peer: libc::socklen_t,
    pub(super) pidfd: c_int,

    pub(super) creds_mask: u64,

    /// What several calls of `recvmsg()` brought for one message.
    pub(super) fds: *mut c_int,
    pub(super) n_fds: usize,
    pub(super) got_ctrunc: bool,

    pub(super) exec_path: *mut c_char,
    pub(super) exec_argv: *mut *mut c_char,

    pub(super) origin_id: u64,
    pub(super) busexec_pid: libc::pid_t,

    pub(super) iteration_counter: c_uint,

    pub(super) input_io_event_source: *mut sd_event_source,
    pub(super) output_io_event_source: *mut sd_event_source,
    pub(super) time_event_source: *mut sd_event_source,
    pub(super) quit_event_source: *mut sd_event_source,
    pub(super) inotify_event_source: *mut sd_event_source,
    pub(super) event: *mut sd_event,
    pub(super) event_priority: c_int,

    pub(super) tid: libc::pid_t,

    pub(super) current_message: *mut sd_bus_message,
    pub(super) current_slot: *mut sd_bus_slot,
    pub(super) current_handler: sd_bus_message_handler_t,
    pub(super) current_userdata: *mut c_void,

    pub(super) default_bus_ptr: *mut *mut sd_bus,

    pub(super) description: *mut c_char,
    pub(super) patch_sender: *mut c_char,

    pub(super) track_queue: *mut sd_bus_track,

    pub(super) slots: *mut sd_bus_slot,
    pub(super) tracks: *mut sd_bus_track,

    pub(super) inotify_watches: Vec<c_int>,

    /// 0 is `$SYSTEMD_BUS_TIMEOUT` or the default.
    pub(super) method_call_timeout: Usec,
}

// bus-message.h

#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct BusMessageHeader {
    pub endian: u8,
    pub type_: u8,
    pub flags: u8,
    pub version: u8,
    pub body_size: u32,
    pub serial: u32,
    pub fields_size: u32,
}

/// Unlike the rest of a message this is not valid if it is all zeros, but only [`Self::ZERO`] and what is made from it exists.
pub(super) struct BusMessageContainer {
    pub enclosing: u8,

    /// Indexes into the signature.
    pub index: usize,
    pub saved_index: usize,
    pub signature: *mut c_char,

    pub before: usize,
    pub begin: usize,
    pub end: usize,

    /// Where the size of the array is, if this is one.
    pub array_size: *mut u32,

    pub peeked_signature: *mut c_char,
}

impl BusMessageContainer {
    pub(super) const ZERO: Self = Self {
        enclosing: 0,
        index: 0,
        saved_index: 0,
        signature: ptr::null_mut(),
        before: 0,
        begin: 0,
        end: 0,
        array_size: ptr::null_mut(),
        peeked_signature: ptr::null_mut(),
    };
}

pub(super) struct BusMessageBodyPart {
    pub next: *mut BusMessageBodyPart,
    pub data: *mut u8,
    pub mmap_begin: *mut c_void,
    pub size: usize,
    pub mapped: usize,
    pub allocated: usize,
    pub memfd_offset: u64,
    pub memfd: c_int,
    pub free_this: bool,
    pub munmap_this: bool,
    pub sealed: bool,
    pub is_zero: bool,
}

impl BusMessageBodyPart {
    pub(super) const EMPTY: Self = Self {
        next: ptr::null_mut(),
        data: ptr::null_mut(),
        mmap_begin: ptr::null_mut(),
        size: 0,
        mapped: 0,
        allocated: 0,
        memfd_offset: 0,
        memfd: -libc::EBADF,
        free_this: false,
        munmap_this: false,
        sealed: false,
        is_zero: false,
    };
}

pub struct sd_bus_message {
    /// References of users. Each of them is one to the bus as well.
    pub(super) n_ref: c_uint,
    /// References of the queues of the bus, which do not keep it: otherwise a bus and a message that it has queued would never be freed.
    pub(super) n_queued: c_uint,

    pub(super) bus: *mut sd_bus,

    pub(super) reply_cookie: u64,

    // These point into the header or, for messages that never were on the wire, to constants.
    pub(super) path: *const c_char,
    pub(super) interface: *const c_char,
    pub(super) member: *const c_char,
    pub(super) destination: *const c_char,
    pub(super) sender: *const c_char,

    pub(super) error: sd_bus_error,

    pub(super) creds: sd_bus_creds,

    pub(super) monotonic: Usec,
    pub(super) realtime: Usec,
    pub(super) seqnum: u64,

    pub(super) sealed: bool,
    pub(super) dont_send: bool,
    pub(super) allow_fds: bool,
    pub(super) free_header: bool,
    pub(super) free_fds: bool,
    /// Memory ran out while something was added, so what is there is not complete.
    pub(super) poisoned: bool,
    pub(super) sensitive: bool,

    /// Points to `inline_header` until there are fields.
    pub(super) header: *mut BusMessageHeader,
    pub(super) inline_header: BusMessageHeader,

    pub(super) fields_size: usize,
    pub(super) body_size: usize,
    pub(super) user_body_size: usize,

    pub(super) body: BusMessageBodyPart,
    pub(super) body_end: *mut BusMessageBodyPart,
    pub(super) n_body_parts: usize,

    pub(super) rindex: usize,
    pub(super) cached_rindex_part: *mut BusMessageBodyPart,
    pub(super) cached_rindex_part_begin: usize,

    pub(super) n_fds: usize,
    pub(super) fds: *mut c_int,

    pub(super) root_container: BusMessageContainer,
    pub(super) containers: Vec<BusMessageContainer>,

    /// Not empty once the message was prepared for writing.
    pub(super) iovec: Vec<libc::iovec>,

    pub(super) label: *mut c_char,

    /// From a vtable: a reply to this message has to have this signature.
    pub(super) enforced_reply_signature: *const c_char,

    pub(super) timeout: Usec,

    pub(super) read_counter: u64,
}

// bus-creds.h

pub struct sd_bus_creds {
    /// 0 for those that are part of a message.
    pub(super) n_ref: c_uint,

    pub(super) mask: u64,
    pub(super) augmented: u64,

    pub(super) uid: libc::uid_t,
    pub(super) euid: libc::uid_t,
    pub(super) suid: libc::uid_t,
    pub(super) fsuid: libc::uid_t,
    pub(super) gid: libc::gid_t,
    pub(super) egid: libc::gid_t,
    pub(super) sgid: libc::gid_t,
    pub(super) fsgid: libc::gid_t,

    pub(super) supplementary_gids: Vec<libc::gid_t>,

    pub(super) ppid: libc::pid_t,
    pub(super) pid: libc::pid_t,
    pub(super) tid: libc::pid_t,
    pub(super) pidfd: c_int,

    pub(super) comm: *mut c_char,
    pub(super) tid_comm: *mut c_char,
    pub(super) exe: *mut c_char,

    /// The arguments, each with its NUL byte.
    pub(super) cmdline: Vec<u8>,
    pub(super) cmdline_array: *mut *mut c_char,

    pub(super) cgroup: *mut c_char,
    pub(super) session: *mut c_char,
    pub(super) unit: *mut c_char,
    pub(super) user_unit: *mut c_char,
    pub(super) slice: *mut c_char,
    pub(super) user_slice: *mut c_char,

    pub(super) tty: *mut c_char,

    /// Inheritable, permitted, effective, bounding.
    pub(super) capability: Option<[u64; 4]>,

    pub(super) audit_session_id: u32,
    pub(super) audit_login_uid: libc::uid_t,

    pub(super) label: *mut c_char,

    pub(super) unique_name: *mut c_char,

    pub(super) well_known_names: *mut *mut c_char,
    pub(super) well_known_names_driver: bool,
    pub(super) well_known_names_local: bool,

    pub(super) cgroup_root: *mut c_char,

    pub(super) description: *mut c_char,
    pub(super) unescaped_description: *mut c_char,
}

// bus-match.h

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub(super) enum BusMatchNodeType {
    Root,
    Value,
    Leaf,

    Sender,
    MessageType,
    Destination,
    Interface,
    Member,
    Path,
    PathNamespace,
    // The number of the argument, up to 63.
    Arg(u8),
    ArgPath(u8),
    ArgNamespace(u8),
    ArgHas(u8),
}

pub(super) struct BusMatchNode {
    pub type_: BusMatchNodeType,
    pub parent: *mut BusMatchNode,
    pub next: *mut BusMatchNode,
    pub prev: *mut BusMatchNode,
    pub child: *mut BusMatchNode,

    // Of a value.
    pub str: *mut c_char,
    pub u8: u8,
    /// Of a leaf: the slot.
    pub callback: *mut sd_bus_slot,
    /// Of a node that looks its values up instead of comparing each. Then `child` is NULL.
    pub children: HashMap<MatchValue, *mut BusMatchNode>,
}

#[derive(PartialEq, Eq, Hash)]
pub(super) enum MatchValue {
    String(Box<CStr>),
    Type(u8),
}

pub(super) struct BusMatchComponent {
    pub type_: BusMatchNodeType,
    pub value_u8: u8,
    /// NULL for a message type.
    pub value_str: Owned<c_char>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum BusMatchScope {
    Generic,
    Local,
    Driver,
}

// bus-track.c

pub(super) struct BusTrackItem {
    pub n_ref: c_uint,
    pub track: *mut sd_bus_track,
    pub name: *mut c_char,
    pub slot: *mut sd_bus_slot,
}

pub struct sd_bus_track {
    pub(super) n_ref: c_uint,
    /// Whether a name is being added right now.
    pub(super) n_adding: c_uint,
    pub(super) bus: *mut sd_bus,
    pub(super) handler: sd_bus_track_handler_t,
    pub(super) userdata: *mut c_void,
    pub(super) names: BTreeMap<Box<CStr>, *mut BusTrackItem>,
    pub(super) queue_next: *mut sd_bus_track,
    pub(super) queue_prev: *mut sd_bus_track,
    /// The name that `sd_bus_track_next()` returned last.
    pub(super) iterator: Option<Box<CStr>>,
    pub(super) in_list: bool,
    pub(super) in_queue: bool,
    pub(super) modified: bool,
    pub(super) recursive: bool,
    pub(super) destroy_callback: sd_bus_destroy_t,
    pub(super) tracks_next: *mut sd_bus_track,
    pub(super) tracks_prev: *mut sd_bus_track,
}

/// Lists of tables that `sd_bus_error_add_map()` got. They are the program's and stay forever.
pub(super) struct ErrorMaps(pub Mutex<Vec<*const sd_bus_error_map>>);

// SAFETY: nobody writes to the tables.
unsafe impl Sync for ErrorMaps {}
