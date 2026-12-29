//! What a program needs before anything else works: the tables of the firmware, memory, and an end for internal errors. Upstream has this in
//! `util.c`, `efi-log.c` and in the macro `DEFINE_EFI_MAIN_FUNCTION()`.

use core::alloc::{GlobalAlloc, Layout};
use core::ptr;
use core::sync::atomic::{AtomicPtr, Ordering::Relaxed};

use crate::efi::{EFI_LOADER_DATA, EFI_SUCCESS, EFI_SYSTEM_TABLE};

/// `ST`. There is one processor and no other thread, atomic only makes that safe to write down.
static SYSTEM_TABLE: AtomicPtr<EFI_SYSTEM_TABLE> = AtomicPtr::new(ptr::null_mut());

/// Has to come first in every program.
///
/// # Safety
///
/// `table` is what the firmware has passed to `efi_main()`.
pub unsafe fn init(table: *mut EFI_SYSTEM_TABLE) {
    SYSTEM_TABLE.store(table, Relaxed);
}

pub fn system_table() -> *mut EFI_SYSTEM_TABLE {
    SYSTEM_TABLE.load(Relaxed)
}

/// What the firmware aligns every allocation to.
const POOL_ALIGNMENT: usize = 8;

struct Pool;

// SAFETY: the memory comes from the firmware, and is not used after FreePool().
unsafe impl GlobalAlloc for Pool {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let table = system_table();
        if table.is_null() || layout.align() > POOL_ALIGNMENT {
            return ptr::null_mut();
        }
        let mut p = ptr::null_mut();
        // SAFETY: the table is the one of the firmware, and there is a place for the result.
        let status = unsafe {
            ((*(*table).BootServices).AllocatePool)(EFI_LOADER_DATA, layout.size(), &raw mut p)
        };
        if status == EFI_SUCCESS {
            p.cast()
        } else {
            ptr::null_mut()
        }
    }

    unsafe fn dealloc(&self, p: *mut u8, _layout: Layout) {
        // SAFETY: from alloc(), so the table is there.
        unsafe { ((*(*system_table()).BootServices).FreePool)(p.cast()) };
    }
}

#[global_allocator]
static POOL: Pool = Pool;

#[panic_handler]
fn panic(_: &core::panic::PanicInfo<'_>) -> ! {
    loop {
        core::hint::spin_loop();
    }
}
