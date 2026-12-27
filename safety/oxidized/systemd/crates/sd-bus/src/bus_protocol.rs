//! Constants of the wire protocol and of the bus driver (bus-protocol.h).

pub const BUS_LITTLE_ENDIAN: u8 = b'l';
pub const BUS_BIG_ENDIAN: u8 = b'B';
pub const BUS_NATIVE_ENDIAN: u8 = if cfg!(target_endian = "big") {
    BUS_BIG_ENDIAN
} else {
    BUS_LITTLE_ENDIAN
};

pub const BUS_MESSAGE_NO_REPLY_EXPECTED: u8 = 1 << 0;
pub const BUS_MESSAGE_NO_AUTO_START: u8 = 1 << 1;
pub const BUS_MESSAGE_ALLOW_INTERACTIVE_AUTHORIZATION: u8 = 1 << 2;

pub const BUS_MESSAGE_HEADER_INVALID: u8 = 0;
pub const BUS_MESSAGE_HEADER_PATH: u8 = 1;
pub const BUS_MESSAGE_HEADER_INTERFACE: u8 = 2;
pub const BUS_MESSAGE_HEADER_MEMBER: u8 = 3;
pub const BUS_MESSAGE_HEADER_ERROR_NAME: u8 = 4;
pub const BUS_MESSAGE_HEADER_REPLY_SERIAL: u8 = 5;
pub const BUS_MESSAGE_HEADER_DESTINATION: u8 = 6;
pub const BUS_MESSAGE_HEADER_SENDER: u8 = 7;
pub const BUS_MESSAGE_HEADER_SIGNATURE: u8 = 8;
pub const BUS_MESSAGE_HEADER_UNIX_FDS: u8 = 9;

/// Parameters of RequestName.
pub const BUS_NAME_ALLOW_REPLACEMENT: u32 = 1 << 0;
pub const BUS_NAME_REPLACE_EXISTING: u32 = 1 << 1;
pub const BUS_NAME_DO_NOT_QUEUE: u32 = 1 << 2;

/// What RequestName returns.
pub const BUS_NAME_PRIMARY_OWNER: u32 = 1;
pub const BUS_NAME_IN_QUEUE: u32 = 2;
pub const BUS_NAME_EXISTS: u32 = 3;
pub const BUS_NAME_ALREADY_OWNER: u32 = 4;

/// What ReleaseName returns.
pub const BUS_NAME_RELEASED: u32 = 1;
pub const BUS_NAME_NON_EXISTENT: u32 = 2;
pub const BUS_NAME_NOT_OWNER: u32 = 3;

/// What StartServiceByName returns.
pub const BUS_START_REPLY_SUCCESS: u32 = 1;
pub const BUS_START_REPLY_ALREADY_RUNNING: u32 = 2;

pub const BUS_MESSAGE_SIZE_MAX: usize = 128 * 1024 * 1024;
pub const BUS_AUTH_SIZE_MAX: usize = 64 * 1024;
pub const BUS_CONTAINER_DEPTH: usize = 128;
pub const BUS_ARRAY_MAX_SIZE: usize = 64 * 1024 * 1024;
pub const BUS_FDS_MAX: usize = 1024;
pub const BUS_EXEC_ARGV_MAX: usize = 256;
pub const BUS_WQUEUE_MAX: usize = 384 * 1024;
pub const BUS_RQUEUE_MAX: usize = 384 * 1024;
