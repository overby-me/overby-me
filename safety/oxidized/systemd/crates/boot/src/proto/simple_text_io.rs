use core::ptr;

use crate::efi::*;
use crate::efi_string::CStr16;
use crate::firmware::{Interface, Protocol};
use crate::runtime::ST;

pub const EFI_SHIFT_STATE_VALID: u32 = 0x80000000;
pub const EFI_RIGHT_SHIFT_PRESSED: u32 = 0x01;
pub const EFI_LEFT_SHIFT_PRESSED: u32 = 0x02;
pub const EFI_RIGHT_CONTROL_PRESSED: u32 = 0x04;
pub const EFI_LEFT_CONTROL_PRESSED: u32 = 0x08;
pub const EFI_RIGHT_ALT_PRESSED: u32 = 0x10;
pub const EFI_LEFT_ALT_PRESSED: u32 = 0x20;
pub const EFI_RIGHT_LOGO_PRESSED: u32 = 0x40;
pub const EFI_LEFT_LOGO_PRESSED: u32 = 0x80;

pub const EFI_BLACK: usize = 0x00;
pub const EFI_BLUE: usize = 0x01;
pub const EFI_GREEN: usize = 0x02;
pub const EFI_CYAN: usize = EFI_BLUE | EFI_GREEN;
pub const EFI_RED: usize = 0x04;
pub const EFI_MAGENTA: usize = EFI_BLUE | EFI_RED;
pub const EFI_BROWN: usize = EFI_GREEN | EFI_RED;
pub const EFI_LIGHTGRAY: usize = EFI_BLUE | EFI_GREEN | EFI_RED;
pub const EFI_BRIGHT: usize = 0x08;
pub const EFI_DARKGRAY: usize = EFI_BLACK | EFI_BRIGHT;
pub const EFI_LIGHTBLUE: usize = EFI_BLUE | EFI_BRIGHT;
pub const EFI_LIGHTGREEN: usize = EFI_GREEN | EFI_BRIGHT;
pub const EFI_LIGHTCYAN: usize = EFI_CYAN | EFI_BRIGHT;
pub const EFI_LIGHTRED: usize = EFI_RED | EFI_BRIGHT;
pub const EFI_LIGHTMAGENTA: usize = EFI_MAGENTA | EFI_BRIGHT;
pub const EFI_YELLOW: usize = EFI_BROWN | EFI_BRIGHT;
pub const EFI_WHITE: usize = EFI_LIGHTGRAY | EFI_BRIGHT;

pub const fn EFI_TEXT_ATTR(fg: usize, bg: usize) -> usize {
    fg | bg << 4
}

pub const fn EFI_TEXT_ATTR_SWAP(c: usize) -> usize {
    EFI_TEXT_ATTR((c & 0xf0) >> 4, c & 0x0f)
}

pub const SCAN_NULL: u16 = 0x000;
pub const SCAN_UP: u16 = 0x001;
pub const SCAN_DOWN: u16 = 0x002;
pub const SCAN_RIGHT: u16 = 0x003;
pub const SCAN_LEFT: u16 = 0x004;
pub const SCAN_HOME: u16 = 0x005;
pub const SCAN_END: u16 = 0x006;
pub const SCAN_INSERT: u16 = 0x007;
pub const SCAN_DELETE: u16 = 0x008;
pub const SCAN_PAGE_UP: u16 = 0x009;
pub const SCAN_PAGE_DOWN: u16 = 0x00a;
pub const SCAN_F1: u16 = 0x00b;
pub const SCAN_F2: u16 = 0x00c;
pub const SCAN_F3: u16 = 0x00d;
pub const SCAN_F10: u16 = 0x014;
pub const SCAN_ESC: u16 = 0x017;
pub const SCAN_VOLUME_UP: u16 = 0x080;
pub const SCAN_VOLUME_DOWN: u16 = 0x081;
pub const SCAN_SUSPEND: u16 = 0x102;

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct EFI_INPUT_KEY {
    pub ScanCode: u16,
    pub UnicodeChar: u16,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct EFI_KEY_STATE {
    pub KeyShiftState: u32,
    pub KeyToggleState: u8,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct EFI_KEY_DATA {
    pub Key: EFI_INPUT_KEY,
    pub KeyState: EFI_KEY_STATE,
}

#[repr(C)]
pub struct EFI_SIMPLE_TEXT_INPUT_PROTOCOL {
    pub Reset:
        unsafe extern "efiapi" fn(this: *mut Self, extended_verification: BOOLEAN) -> EFI_STATUS,
    pub ReadKeyStroke:
        unsafe extern "efiapi" fn(this: *mut Self, key: *mut EFI_INPUT_KEY) -> EFI_STATUS,
    pub WaitForKey: EFI_EVENT,
}

#[repr(C)]
pub struct EFI_SIMPLE_TEXT_INPUT_EX_PROTOCOL {
    pub Reset: Unused,
    pub ReadKeyStrokeEx:
        unsafe extern "efiapi" fn(this: *mut Self, key_data: *mut EFI_KEY_DATA) -> EFI_STATUS,
    pub WaitForKeyEx: EFI_EVENT,
    pub SetState: Unused,
    pub RegisterKeyNotify: Unused,
    pub UnregisterKeyNotify: Unused,
}

// SAFETY: from the specification.
unsafe impl Protocol for EFI_SIMPLE_TEXT_INPUT_EX_PROTOCOL {
    const GUID: EFI_GUID = EFI_GUID::new(
        0xdd9e7534,
        0x7762,
        0x4698,
        [0x8c, 0x14, 0xf5, 0x85, 0x17, 0xa6, 0x25, 0xaa],
    );
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct SIMPLE_TEXT_OUTPUT_MODE {
    /// The number of modes, not the last one.
    pub MaxMode: i32,
    pub Mode: i32,
    pub Attribute: i32,
    pub CursorColumn: i32,
    pub CursorRow: i32,
    pub CursorVisible: BOOLEAN,
}

#[repr(C)]
pub struct EFI_SIMPLE_TEXT_OUTPUT_PROTOCOL {
    pub Reset:
        unsafe extern "efiapi" fn(this: *mut Self, extended_verification: BOOLEAN) -> EFI_STATUS,
    pub OutputString: unsafe extern "efiapi" fn(this: *mut Self, string: *const u16) -> EFI_STATUS,
    pub TestString: unsafe extern "efiapi" fn(this: *mut Self, string: *const u16) -> EFI_STATUS,
    pub QueryMode: unsafe extern "efiapi" fn(
        this: *mut Self,
        mode_number: usize,
        columns: *mut usize,
        rows: *mut usize,
    ) -> EFI_STATUS,
    pub SetMode: unsafe extern "efiapi" fn(this: *mut Self, mode_number: usize) -> EFI_STATUS,
    pub SetAttribute: unsafe extern "efiapi" fn(this: *mut Self, attribute: usize) -> EFI_STATUS,
    pub ClearScreen: unsafe extern "efiapi" fn(this: *mut Self) -> EFI_STATUS,
    pub SetCursorPosition:
        unsafe extern "efiapi" fn(this: *mut Self, column: usize, row: usize) -> EFI_STATUS,
    pub EnableCursor: unsafe extern "efiapi" fn(this: *mut Self, visible: BOOLEAN) -> EFI_STATUS,
    pub Mode: *const SIMPLE_TEXT_OUTPUT_MODE,
}

// SAFETY: from the specification.
unsafe impl Protocol for EFI_SIMPLE_TEXT_OUTPUT_PROTOCOL {
    const GUID: EFI_GUID = EFI_GUID::new(
        0x387477c2,
        0x69c7,
        0x11d2,
        [0x8e, 0x39, 0x00, 0xa0, 0xc9, 0x69, 0x72, 0x3b],
    );
}

pub type TextInput = Interface<EFI_SIMPLE_TEXT_INPUT_PROTOCOL>;
pub type TextInputEx = Interface<EFI_SIMPLE_TEXT_INPUT_EX_PROTOCOL>;
pub type TextOutput = Interface<EFI_SIMPLE_TEXT_OUTPUT_PROTOCOL>;

/// `ST->ConIn`
///
/// # Panics
///
/// Without one. The firmware starts no program before it has a console.
pub fn con_in() -> TextInput {
    // SAFETY: from the table of the firmware.
    let input = unsafe { Interface::new(ST().ConIn) };
    let Some(input) = input else {
        crate::efi_log::freeze()
    };
    input
}

/// `ST->ConOut`
pub fn con_out() -> TextOutput {
    // SAFETY: from the table of the firmware.
    let output = unsafe { Interface::new(ST().ConOut) };
    let Some(output) = output else {
        crate::efi_log::freeze()
    };
    output
}

impl TextInput {
    pub fn reset(self, extended_verification: bool) -> EFI_STATUS {
        // SAFETY: the console is there.
        unsafe { (self.Reset)(self.as_ptr(), extended_verification.into()) }
    }

    pub fn read_key_stroke(self) -> Result<EFI_INPUT_KEY> {
        let mut key = EFI_INPUT_KEY::default();
        // SAFETY: there is a place for the result.
        unsafe { (self.ReadKeyStroke)(self.as_ptr(), &raw mut key) }.ok()?;
        Ok(key)
    }
}

impl TextInputEx {
    pub fn read_key_stroke_ex(self) -> Result<EFI_KEY_DATA> {
        let mut key = EFI_KEY_DATA::default();
        // SAFETY: there is a place for the result.
        unsafe { (self.ReadKeyStrokeEx)(self.as_ptr(), &raw mut key) }.ok()?;
        Ok(key)
    }
}

impl TextOutput {
    pub fn mode(self) -> SIMPLE_TEXT_OUTPUT_MODE {
        // SAFETY: the specification says that it is always there.
        unsafe { ptr::read(self.Mode) }
    }

    pub fn reset(self, extended_verification: bool) -> EFI_STATUS {
        // SAFETY: the console is there.
        unsafe { (self.Reset)(self.as_ptr(), extended_verification.into()) }
    }

    pub fn output_string(self, s: &CStr16) -> EFI_STATUS {
        // SAFETY: the string has a NUL.
        unsafe { (self.OutputString)(self.as_ptr(), s.as_ptr()) }
    }

    pub fn test_string(self, s: &CStr16) -> EFI_STATUS {
        // SAFETY: the string has a NUL.
        unsafe { (self.TestString)(self.as_ptr(), s.as_ptr()) }
    }

    /// Columns and rows
    pub fn query_mode(self, mode: usize) -> Result<(usize, usize)> {
        let (mut columns, mut rows) = (0, 0);
        // SAFETY: there are places for the results.
        unsafe { (self.QueryMode)(self.as_ptr(), mode, &raw mut columns, &raw mut rows) }.ok()?;
        Ok((columns, rows))
    }

    pub fn set_mode(self, mode: usize) -> EFI_STATUS {
        // SAFETY: the firmware checks the number.
        unsafe { (self.SetMode)(self.as_ptr(), mode) }
    }

    pub fn set_attribute(self, attribute: usize) -> EFI_STATUS {
        // SAFETY: the firmware checks the number.
        unsafe { (self.SetAttribute)(self.as_ptr(), attribute) }
    }

    pub fn clear_screen(self) -> EFI_STATUS {
        // SAFETY: the console is there.
        unsafe { (self.ClearScreen)(self.as_ptr()) }
    }

    pub fn set_cursor_position(self, column: usize, row: usize) -> EFI_STATUS {
        // SAFETY: the firmware checks the numbers.
        unsafe { (self.SetCursorPosition)(self.as_ptr(), column, row) }
    }

    pub fn enable_cursor(self, visible: bool) -> EFI_STATUS {
        // SAFETY: the console is there.
        unsafe { (self.EnableCursor)(self.as_ptr(), visible.into()) }
    }
}
