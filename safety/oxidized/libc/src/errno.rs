use core::cell::Cell;
use core::ffi::c_int;

#[thread_local]
static ERRNO: Cell<c_int> = Cell::new(0);

#[no_mangle]
pub extern "C" fn __errno_location() -> *mut c_int {
    ERRNO.as_ptr()
}

#[inline]
pub fn get() -> c_int {
    ERRNO.get()
}

#[inline]
pub fn set(e: c_int) {
    ERRNO.set(e);
}

/// -1 with `errno`, for functions that fail like this.
#[cold]
pub fn fail(e: c_int) -> c_int {
    set(e);
    -1
}

/// What a system call returned, as C has it.
#[inline]
pub fn check(r: isize) -> isize {
    if r > -4096 && r < 0 {
        set(-r as c_int);
        -1
    } else {
        r
    }
}
