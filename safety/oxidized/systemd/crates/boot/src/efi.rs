//! `src/boot/efi.h`: what the firmware offers, as in the UEFI specification.
//!
//! Constants of enumerations are plain numbers: the firmware may use values that we do not know. What the firmware writes as a boolean is a
//! [`BOOLEAN`], since anything but 0 and 1 in a `bool` would be undefined.

use core::ffi::c_void;
use core::fmt;
use core::ptr;

/// What a function of the firmware returns. The highest bit makes it an error, otherwise anything but [`EFI_SUCCESS`] is a warning. Like
/// upstream we treat both the same: only `EFI_SUCCESS` is `Ok`.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EFI_STATUS(pub usize);

/// What C returns as an `EFI_STATUS`.
pub type Result<T = ()> = core::result::Result<T, EFI_STATUS>;

pub const EFI_ERROR_MASK: usize = 1 << (usize::BITS - 1);

const fn error(n: usize) -> EFI_STATUS {
    EFI_STATUS(EFI_ERROR_MASK | n)
}

impl EFI_STATUS {
    pub const fn is_error(self) -> bool {
        self.0 & EFI_ERROR_MASK != 0
    }

    pub fn ok(self) -> Result {
        if self == EFI_SUCCESS {
            Ok(())
        } else {
            Err(self)
        }
    }
}

impl From<Result> for EFI_STATUS {
    fn from(r: Result) -> Self {
        r.err().unwrap_or(EFI_SUCCESS)
    }
}

/// What `%m` prints.
impl fmt::Display for EFI_STATUS {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match crate::efi_string::status_to_string(*self) {
            Some(s) => f.pad(s),
            None => write!(f, "{:#x}", self.0),
        }
    }
}

pub const EFI_SUCCESS: EFI_STATUS = EFI_STATUS(0);
pub const EFI_WARN_UNKNOWN_GLYPH: EFI_STATUS = EFI_STATUS(1);
pub const EFI_WARN_DELETE_FAILURE: EFI_STATUS = EFI_STATUS(2);
pub const EFI_WARN_WRITE_FAILURE: EFI_STATUS = EFI_STATUS(3);
pub const EFI_WARN_BUFFER_TOO_SMALL: EFI_STATUS = EFI_STATUS(4);
pub const EFI_WARN_STALE_DATA: EFI_STATUS = EFI_STATUS(5);
pub const EFI_WARN_FILE_SYSTEM: EFI_STATUS = EFI_STATUS(6);
pub const EFI_WARN_RESET_REQUIRED: EFI_STATUS = EFI_STATUS(7);

pub const EFI_LOAD_ERROR: EFI_STATUS = error(1);
pub const EFI_INVALID_PARAMETER: EFI_STATUS = error(2);
pub const EFI_UNSUPPORTED: EFI_STATUS = error(3);
pub const EFI_BAD_BUFFER_SIZE: EFI_STATUS = error(4);
pub const EFI_BUFFER_TOO_SMALL: EFI_STATUS = error(5);
pub const EFI_NOT_READY: EFI_STATUS = error(6);
pub const EFI_DEVICE_ERROR: EFI_STATUS = error(7);
pub const EFI_WRITE_PROTECTED: EFI_STATUS = error(8);
pub const EFI_OUT_OF_RESOURCES: EFI_STATUS = error(9);
pub const EFI_VOLUME_CORRUPTED: EFI_STATUS = error(10);
pub const EFI_VOLUME_FULL: EFI_STATUS = error(11);
pub const EFI_NO_MEDIA: EFI_STATUS = error(12);
pub const EFI_MEDIA_CHANGED: EFI_STATUS = error(13);
pub const EFI_NOT_FOUND: EFI_STATUS = error(14);
pub const EFI_ACCESS_DENIED: EFI_STATUS = error(15);
pub const EFI_NO_RESPONSE: EFI_STATUS = error(16);
pub const EFI_NO_MAPPING: EFI_STATUS = error(17);
pub const EFI_TIMEOUT: EFI_STATUS = error(18);
pub const EFI_NOT_STARTED: EFI_STATUS = error(19);
pub const EFI_ALREADY_STARTED: EFI_STATUS = error(20);
pub const EFI_ABORTED: EFI_STATUS = error(21);
pub const EFI_ICMP_ERROR: EFI_STATUS = error(22);
pub const EFI_TFTP_ERROR: EFI_STATUS = error(23);
pub const EFI_PROTOCOL_ERROR: EFI_STATUS = error(24);
pub const EFI_INCOMPATIBLE_VERSION: EFI_STATUS = error(25);
pub const EFI_SECURITY_VIOLATION: EFI_STATUS = error(26);
pub const EFI_CRC_ERROR: EFI_STATUS = error(27);
pub const EFI_END_OF_MEDIA: EFI_STATUS = error(28);
pub const EFI_ERROR_RESERVED_29: EFI_STATUS = error(29);
pub const EFI_ERROR_RESERVED_30: EFI_STATUS = error(30);
pub const EFI_END_OF_FILE: EFI_STATUS = error(31);
pub const EFI_INVALID_LANGUAGE: EFI_STATUS = error(32);
pub const EFI_COMPROMISED_DATA: EFI_STATUS = error(33);
pub const EFI_IP_ADDRESS_CONFLICT: EFI_STATUS = error(34);
pub const EFI_HTTP_ERROR: EFI_STATUS = error(35);

/// Something that the firmware knows. Only the firmware makes them, and it checks each that it is given.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EFI_HANDLE(*mut c_void);

impl EFI_HANDLE {
    pub const NULL: Self = Self(ptr::null_mut());

    pub fn is_null(self) -> bool {
        self.0.is_null()
    }
}

pub type EFI_EVENT = *mut c_void;
pub type EFI_TPL = usize;
pub type EFI_LBA = u64;
pub type EFI_PHYSICAL_ADDRESS = u64;

/// `BOOLEAN` as the firmware writes it.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BOOLEAN(pub u8);

impl BOOLEAN {
    pub const fn get(self) -> bool {
        self.0 != 0
    }
}

impl From<bool> for BOOLEAN {
    fn from(b: bool) -> Self {
        Self(b.into())
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EFI_GUID {
    pub Data1: u32,
    pub Data2: u16,
    pub Data3: u16,
    pub Data4: [u8; 8],
}

impl EFI_GUID {
    pub const fn new(Data1: u32, Data2: u16, Data3: u16, Data4: [u8; 8]) -> Self {
        Self {
            Data1,
            Data2,
            Data3,
            Data4,
        }
    }

    /// As in memory, on a disk and in variables.
    pub fn from_bytes(b: &[u8; 16]) -> Self {
        let [a0, a1, a2, a3, b0, b1, c0, c1, d @ ..] = *b;
        Self::new(
            u32::from_le_bytes([a0, a1, a2, a3]),
            u16::from_le_bytes([b0, b1]),
            u16::from_le_bytes([c0, c1]),
            d,
        )
    }

    pub fn to_bytes(self) -> [u8; 16] {
        let mut b = [0; 16];
        b[..4].copy_from_slice(&self.Data1.to_le_bytes());
        b[4..6].copy_from_slice(&self.Data2.to_le_bytes());
        b[6..8].copy_from_slice(&self.Data3.to_le_bytes());
        b[8..].copy_from_slice(&self.Data4);
        b
    }
}

/// `GUID_FORMAT_STR`
impl fmt::Display for EFI_GUID {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let [a, b, c, d, e, g, h, i] = self.Data4;
        write!(
            f,
            "{:08X}-{:04X}-{:04X}-{a:02X}{b:02X}-{c:02X}{d:02X}{e:02X}{g:02X}{h:02X}{i:02X}",
            self.Data1, self.Data2, self.Data3
        )
    }
}

pub const EFI_GLOBAL_VARIABLE_GUID: EFI_GUID = EFI_GUID::new(
    0x8be4df61,
    0x93ca,
    0x11d2,
    [0xaa, 0x0d, 0x00, 0xe0, 0x98, 0x03, 0x2b, 0x8c],
);
pub const EFI_IMAGE_SECURITY_DATABASE_GUID: EFI_GUID = EFI_GUID::new(
    0xd719b2cb,
    0x3d3a,
    0x4596,
    [0xa3, 0xbc, 0xda, 0xd0, 0x0e, 0x67, 0x65, 0x6f],
);
pub const EFI_CUSTOM_MODE_ENABLE_GUID: EFI_GUID = EFI_GUID::new(
    0xc076ec0c,
    0x7028,
    0x4399,
    [0xa0, 0x72, 0x71, 0xee, 0x5c, 0x44, 0x8b, 0x9f],
);
pub const EFI_SYSTEM_RESOURCE_TABLE_GUID: EFI_GUID = EFI_GUID::new(
    0xb122a263,
    0x3661,
    0x4f68,
    [0x99, 0x29, 0x78, 0xf8, 0xb0, 0xd6, 0x21, 0x80],
);
pub const SHIM_LOCK_GUID: EFI_GUID = EFI_GUID::new(
    0x605dab50,
    0xe046,
    0x4300,
    [0xab, 0xb6, 0x3d, 0xd8, 0x10, 0xdd, 0x8b, 0x23],
);

/// EFI System Resource Table (ESRT) Firmware Type Definitions
pub const ESRT_FW_TYPE_SYSTEMFIRMWARE: u32 = 1;
pub const LAST_ATTEMPT_STATUS_SUCCESS: u32 = 0;

pub const EVT_TIMER: u32 = 0x80000000;

pub const EFI_OPEN_PROTOCOL_GET_PROTOCOL: u32 = 0x02;

pub const EFI_VARIABLE_NON_VOLATILE: u32 = 0x01;
pub const EFI_VARIABLE_BOOTSERVICE_ACCESS: u32 = 0x02;
pub const EFI_VARIABLE_RUNTIME_ACCESS: u32 = 0x04;
pub const EFI_VARIABLE_TIME_BASED_AUTHENTICATED_WRITE_ACCESS: u32 = 0x20;

pub const EFI_OS_INDICATIONS_BOOT_TO_FW_UI: u64 = 0x01;

pub const EFI_PAGE_SIZE: usize = 4096;

/// How many pages hold `size` bytes.
pub const fn EFI_SIZE_TO_PAGES(size: usize) -> usize {
    size.div_ceil(EFI_PAGE_SIZE)
}

pub type EFI_TIMER_DELAY = u32;
pub const TimerRelative: EFI_TIMER_DELAY = 2;

pub type EFI_ALLOCATE_TYPE = u32;
pub const AllocateAnyPages: EFI_ALLOCATE_TYPE = 0;
pub const AllocateMaxAddress: EFI_ALLOCATE_TYPE = 1;
pub const AllocateAddress: EFI_ALLOCATE_TYPE = 2;

pub type EFI_MEMORY_TYPE = u32;
pub const EfiLoaderCode: EFI_MEMORY_TYPE = 1;
pub const EfiLoaderData: EFI_MEMORY_TYPE = 2;
pub const EfiBootServicesCode: EFI_MEMORY_TYPE = 3;
pub const EfiRuntimeServicesCode: EFI_MEMORY_TYPE = 5;
pub const EfiACPIReclaimMemory: EFI_MEMORY_TYPE = 9;

pub type EFI_LOCATE_SEARCH_TYPE = u32;
pub const AllHandles: EFI_LOCATE_SEARCH_TYPE = 0;
pub const ByProtocol: EFI_LOCATE_SEARCH_TYPE = 2;

pub type EFI_RESET_TYPE = u32;
pub const EfiResetCold: EFI_RESET_TYPE = 0;
pub const EfiResetWarm: EFI_RESET_TYPE = 1;
pub const EfiResetShutdown: EFI_RESET_TYPE = 2;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EFI_TIME {
    pub Year: u16,
    pub Month: u8,
    pub Day: u8,
    pub Hour: u8,
    pub Minute: u8,
    pub Second: u8,
    pub Pad1: u8,
    pub Nanosecond: u32,
    pub TimeZone: i16,
    pub Daylight: u8,
    pub Pad2: u8,
}

/// A place in a table of functions that nothing here calls.
pub type Unused = *const c_void;

#[repr(C)]
pub struct EFI_TABLE_HEADER {
    pub Signature: u64,
    pub Revision: u32,
    pub HeaderSize: u32,
    pub CRC32: u32,
    pub Reserved: u32,
}

#[repr(C)]
pub struct EFI_BOOT_SERVICES {
    pub Hdr: EFI_TABLE_HEADER,
    pub RaiseTPL: Unused,
    pub RestoreTPL: Unused,
    pub AllocatePages: unsafe extern "efiapi" fn(
        kind: EFI_ALLOCATE_TYPE,
        memory_type: EFI_MEMORY_TYPE,
        pages: usize,
        memory: *mut EFI_PHYSICAL_ADDRESS,
    ) -> EFI_STATUS,
    pub FreePages:
        unsafe extern "efiapi" fn(memory: EFI_PHYSICAL_ADDRESS, pages: usize) -> EFI_STATUS,
    pub GetMemoryMap: Unused,
    pub AllocatePool: unsafe extern "efiapi" fn(
        pool_type: EFI_MEMORY_TYPE,
        size: usize,
        buffer: *mut *mut c_void,
    ) -> EFI_STATUS,
    pub FreePool: unsafe extern "efiapi" fn(buffer: *mut c_void) -> EFI_STATUS,
    pub CreateEvent: unsafe extern "efiapi" fn(
        kind: u32,
        notify_tpl: EFI_TPL,
        notify_function: *const c_void,
        notify_context: *const c_void,
        event: *mut EFI_EVENT,
    ) -> EFI_STATUS,
    pub SetTimer: unsafe extern "efiapi" fn(
        event: EFI_EVENT,
        kind: EFI_TIMER_DELAY,
        trigger_time: u64,
    ) -> EFI_STATUS,
    pub WaitForEvent: unsafe extern "efiapi" fn(
        n_events: usize,
        events: *const EFI_EVENT,
        index: *mut usize,
    ) -> EFI_STATUS,
    pub SignalEvent: Unused,
    pub CloseEvent: unsafe extern "efiapi" fn(event: EFI_EVENT) -> EFI_STATUS,
    pub CheckEvent: unsafe extern "efiapi" fn(event: EFI_EVENT) -> EFI_STATUS,
    pub InstallProtocolInterface: Unused,
    pub ReinstallProtocolInterface: unsafe extern "efiapi" fn(
        handle: EFI_HANDLE,
        protocol: *const EFI_GUID,
        old_interface: *mut c_void,
        new_interface: *mut c_void,
    ) -> EFI_STATUS,
    pub UninstallProtocolInterface: Unused,
    pub HandleProtocol: unsafe extern "efiapi" fn(
        handle: EFI_HANDLE,
        protocol: *const EFI_GUID,
        interface: *mut *mut c_void,
    ) -> EFI_STATUS,
    pub Reserved: Unused,
    pub RegisterProtocolNotify: Unused,
    pub LocateHandle: unsafe extern "efiapi" fn(
        search_type: EFI_LOCATE_SEARCH_TYPE,
        protocol: *const EFI_GUID,
        search_key: *const c_void,
        buffer_size: *mut usize,
        buffer: *mut EFI_HANDLE,
    ) -> EFI_STATUS,
    pub LocateDevicePath: unsafe extern "efiapi" fn(
        protocol: *const EFI_GUID,
        device_path: *mut *const c_void,
        device: *mut EFI_HANDLE,
    ) -> EFI_STATUS,
    pub InstallConfigurationTable:
        unsafe extern "efiapi" fn(guid: *const EFI_GUID, table: *mut c_void) -> EFI_STATUS,
    pub LoadImage: unsafe extern "efiapi" fn(
        boot_policy: BOOLEAN,
        parent_image: EFI_HANDLE,
        device_path: *const c_void,
        source_buffer: *const c_void,
        source_size: usize,
        image: *mut EFI_HANDLE,
    ) -> EFI_STATUS,
    pub StartImage: unsafe extern "efiapi" fn(
        image: EFI_HANDLE,
        exit_data_size: *mut usize,
        exit_data: *mut *mut u16,
    ) -> EFI_STATUS,
    pub Exit: unsafe extern "efiapi" fn(
        image: EFI_HANDLE,
        exit_status: EFI_STATUS,
        exit_data_size: usize,
        exit_data: *mut u16,
    ) -> EFI_STATUS,
    pub UnloadImage: unsafe extern "efiapi" fn(image: EFI_HANDLE) -> EFI_STATUS,
    pub ExitBootServices: Unused,
    pub GetNextMonotonicCount: unsafe extern "efiapi" fn(count: *mut u64) -> EFI_STATUS,
    pub Stall: unsafe extern "efiapi" fn(microseconds: usize) -> EFI_STATUS,
    pub SetWatchdogTimer: unsafe extern "efiapi" fn(
        timeout: usize,
        watchdog_code: u64,
        data_size: usize,
        watchdog_data: *const u16,
    ) -> EFI_STATUS,
    pub ConnectController: unsafe extern "efiapi" fn(
        controller: EFI_HANDLE,
        driver_image: *const EFI_HANDLE,
        remaining_device_path: *const c_void,
        recursive: BOOLEAN,
    ) -> EFI_STATUS,
    pub DisconnectController: unsafe extern "efiapi" fn(
        controller: EFI_HANDLE,
        driver_image: EFI_HANDLE,
        child: EFI_HANDLE,
    ) -> EFI_STATUS,
    pub OpenProtocol: unsafe extern "efiapi" fn(
        handle: EFI_HANDLE,
        protocol: *const EFI_GUID,
        interface: *mut *mut c_void,
        agent: EFI_HANDLE,
        controller: EFI_HANDLE,
        attributes: u32,
    ) -> EFI_STATUS,
    pub CloseProtocol: unsafe extern "efiapi" fn(
        handle: EFI_HANDLE,
        protocol: *const EFI_GUID,
        agent: EFI_HANDLE,
        controller: EFI_HANDLE,
    ) -> EFI_STATUS,
    pub OpenProtocolInformation: Unused,
    pub ProtocolsPerHandle: Unused,
    pub LocateHandleBuffer: unsafe extern "efiapi" fn(
        search_type: EFI_LOCATE_SEARCH_TYPE,
        protocol: *const EFI_GUID,
        search_key: *const c_void,
        n_handles: *mut usize,
        buffer: *mut *mut EFI_HANDLE,
    ) -> EFI_STATUS,
    pub LocateProtocol: unsafe extern "efiapi" fn(
        protocol: *const EFI_GUID,
        registration: *const c_void,
        interface: *mut *mut c_void,
    ) -> EFI_STATUS,
    /// Pairs of a GUID and an interface follow, and a NULL.
    pub InstallMultipleProtocolInterfaces:
        unsafe extern "efiapi" fn(handle: *mut EFI_HANDLE, ...) -> EFI_STATUS,
    pub UninstallMultipleProtocolInterfaces:
        unsafe extern "efiapi" fn(handle: EFI_HANDLE, ...) -> EFI_STATUS,
    pub CalculateCrc32: unsafe extern "efiapi" fn(
        data: *const c_void,
        data_size: usize,
        crc32: *mut u32,
    ) -> EFI_STATUS,
    pub CopyMem: Unused,
    pub SetMem: Unused,
    pub CreateEventEx: Unused,
}

#[repr(C)]
pub struct EFI_RUNTIME_SERVICES {
    pub Hdr: EFI_TABLE_HEADER,
    pub GetTime:
        unsafe extern "efiapi" fn(time: *mut EFI_TIME, capabilities: *mut c_void) -> EFI_STATUS,
    pub SetTime: Unused,
    pub GetWakeupTime: Unused,
    pub SetWakeupTime: Unused,
    pub SetVirtualAddressMap: Unused,
    pub ConvertPointer: Unused,
    pub GetVariable: unsafe extern "efiapi" fn(
        name: *const u16,
        vendor: *const EFI_GUID,
        attributes: *mut u32,
        data_size: *mut usize,
        data: *mut c_void,
    ) -> EFI_STATUS,
    pub GetNextVariableName: Unused,
    pub SetVariable: unsafe extern "efiapi" fn(
        name: *const u16,
        vendor: *const EFI_GUID,
        attributes: u32,
        data_size: usize,
        data: *const c_void,
    ) -> EFI_STATUS,
    pub GetNextHighMonotonicCount: Unused,
    pub ResetSystem: unsafe extern "efiapi" fn(
        kind: EFI_RESET_TYPE,
        status: EFI_STATUS,
        data_size: usize,
        data: *const c_void,
    ),
    pub UpdateCapsule: Unused,
    pub QueryCapsuleCapabilities: Unused,
    pub QueryVariableInfo: Unused,
}

#[repr(C)]
pub struct EFI_CONFIGURATION_TABLE {
    pub VendorGuid: EFI_GUID,
    pub VendorTable: *mut c_void,
}

#[repr(C)]
pub struct EFI_SYSTEM_TABLE {
    pub Hdr: EFI_TABLE_HEADER,
    pub FirmwareVendor: *const u16,
    pub FirmwareRevision: u32,
    pub ConsoleInHandle: EFI_HANDLE,
    pub ConIn: *mut crate::proto::simple_text_io::EFI_SIMPLE_TEXT_INPUT_PROTOCOL,
    pub ConsoleOutHandle: EFI_HANDLE,
    pub ConOut: *mut crate::proto::simple_text_io::EFI_SIMPLE_TEXT_OUTPUT_PROTOCOL,
    pub StandardErrorHandle: EFI_HANDLE,
    pub StdErr: *mut crate::proto::simple_text_io::EFI_SIMPLE_TEXT_OUTPUT_PROTOCOL,
    pub RuntimeServices: *mut EFI_RUNTIME_SERVICES,
    pub BootServices: *mut EFI_BOOT_SERVICES,
    pub NumberOfTableEntries: usize,
    pub ConfigurationTable: *mut EFI_CONFIGURATION_TABLE,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct EFI_SYSTEM_RESOURCE_ENTRY {
    pub FwClass: EFI_GUID,
    pub FwType: u32,
    pub FwVersion: u32,
    pub LowestSupportedFwVersion: u32,
    pub CapsuleFlags: u32,
    pub LastAttemptVersion: u32,
    pub LastAttemptStatus: u32,
}

/// `FwResourceCount` entries follow.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct EFI_SYSTEM_RESOURCE_TABLE {
    pub FwResourceCount: u32,
    pub FwResourceCountMax: u32,
    pub FwResourceVersion: u64,
}
