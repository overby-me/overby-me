//! What a program needs before anything else works: the tables of the firmware, memory, and an end for internal errors. Upstream has this in
//! `util.c`, `efi-log.c` and in the macro `DEFINE_EFI_MAIN_FUNCTION()`.

use core::cell::Cell;
use core::ptr;

use crate::efi::{
    EFI_BOOT_SERVICES, EFI_HANDLE, EFI_RUNTIME_SERVICES, EFI_STATUS, EFI_SYSTEM_TABLE,
};

/// A variable of the program, `static` in C. Only values go in and out, there are no references to it.
#[cfg(target_os = "uefi")]
pub struct Global<T: Copy>(Cell<T>);

// SAFETY: before ExitBootServices() there is one processor and one thread. Events of the firmware interrupt it, but none calls into this
// program.
#[cfg(target_os = "uefi")]
unsafe impl<T: Copy> Sync for Global<T> {}

#[cfg(target_os = "uefi")]
impl<T: Copy> Global<T> {
    pub const fn new(value: T) -> Self {
        Self(Cell::new(value))
    }

    pub fn get(&self) -> T {
        self.0.get()
    }

    pub fn set(&self, value: T) {
        self.0.set(value);
    }
}

/// Here every thread has its own value, since each unit test is a boot loader with a firmware of its own.
#[cfg(not(target_os = "uefi"))]
pub struct Global<T: Copy> {
    initial: T,
    values: std::sync::Mutex<alloc::vec::Vec<(std::thread::ThreadId, Cell<T>)>>,
}

// SAFETY: a thread only gets its own value, under the lock.
#[cfg(not(target_os = "uefi"))]
unsafe impl<T: Copy> Sync for Global<T> {}

#[cfg(not(target_os = "uefi"))]
impl<T: Copy> Global<T> {
    pub const fn new(initial: T) -> Self {
        Self {
            initial,
            values: std::sync::Mutex::new(alloc::vec::Vec::new()),
        }
    }

    pub fn get(&self) -> T {
        let id = std::thread::current().id();
        let values = self.values.lock().unwrap_or_else(|e| e.into_inner());
        values
            .iter()
            .find(|(i, _)| *i == id)
            .map_or(self.initial, |(_, v)| v.get())
    }

    pub fn set(&self, value: T) {
        let id = std::thread::current().id();
        let mut values = self.values.lock().unwrap_or_else(|e| e.into_inner());
        values.retain(|(i, _)| *i != id);
        values.push((id, Cell::new(value)));
    }
}

static SYSTEM_TABLE: Global<*mut EFI_SYSTEM_TABLE> = Global::new(ptr::null_mut());

/// Has to come first in every program.
///
/// # Safety
///
/// `table` is what the firmware has passed to `efi_main()`.
pub unsafe fn init(table: *mut EFI_SYSTEM_TABLE) {
    SYSTEM_TABLE.set(table);
}

pub fn system_table() -> *mut EFI_SYSTEM_TABLE {
    SYSTEM_TABLE.get()
}

/// The tables are for one expression, not to be kept: programs like shim change them.
///
/// # Panics
///
/// If there is no firmware, that is, in a unit test that did not bring one along.
pub fn ST() -> &'static EFI_SYSTEM_TABLE {
    let table = system_table();
    assert!(!table.is_null(), "there is no firmware");
    // SAFETY: from init(), and the firmware keeps it as long as programs run.
    unsafe { &*table }
}

pub fn BS() -> &'static EFI_BOOT_SERVICES {
    // SAFETY: as above, the firmware calls no program without them.
    unsafe { &*ST().BootServices }
}

pub fn RT() -> &'static EFI_RUNTIME_SERVICES {
    // SAFETY: as above.
    unsafe { &*ST().RuntimeServices }
}

/// `DEFINE_EFI_MAIN_FUNCTION()`: what `efi_main()` of a program calls.
///
/// # Safety
///
/// `image` and `table` are what the firmware has passed to `efi_main()`.
pub unsafe fn efi_main(
    image: EFI_HANDLE,
    table: *mut EFI_SYSTEM_TABLE,
    run: fn(EFI_HANDLE) -> crate::efi::Result,
) -> EFI_STATUS {
    // SAFETY: the caller promises it.
    unsafe { init(table) };
    let r = run(image);
    crate::efi_log::log_wait();
    r.into()
}

#[cfg(target_os = "uefi")]
mod memory {
    use core::alloc::{GlobalAlloc, Layout};
    use core::ptr;

    use super::{BS, system_table};
    use crate::efi::{EFI_SUCCESS, EfiLoaderData};

    /// What the firmware aligns every allocation to.
    const POOL_ALIGNMENT: usize = 8;

    struct Pool;

    // SAFETY: the memory comes from the firmware, and is not used after FreePool().
    unsafe impl GlobalAlloc for Pool {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            if system_table().is_null() || layout.align() > POOL_ALIGNMENT {
                return ptr::null_mut();
            }
            let mut p = ptr::null_mut();
            // SAFETY: there is a place for the result.
            let status = unsafe { (BS().AllocatePool)(EfiLoaderData, layout.size(), &raw mut p) };
            if status == EFI_SUCCESS {
                p.cast()
            } else {
                ptr::null_mut()
            }
        }

        unsafe fn dealloc(&self, p: *mut u8, _layout: Layout) {
            // SAFETY: from alloc().
            unsafe { (BS().FreePool)(p.cast()) };
        }
    }

    #[global_allocator]
    static POOL: Pool = Pool;
}

#[cfg(target_os = "uefi")]
#[panic_handler]
fn panic(info: &core::panic::PanicInfo<'_>) -> ! {
    crate::efi_log::efi_assert(info)
}
