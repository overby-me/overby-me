//! `src/boot/graphics.c`

use crate::efi::*;
use crate::efi_log::log_wait;
use crate::firmware::locate_protocol;
use crate::proto::console_control::*;
use crate::proto::simple_text_io::con_out;

/// Changes between text and graphics, on firmware that knows a difference.
pub fn graphics_mode(on: bool) -> Result {
    let control = match locate_protocol::<EFI_CONSOLE_CONTROL_PROTOCOL>() {
        // It is not part of the specification.
        Err(EFI_NOT_FOUND) => return Ok(()),
        r => r?,
    };
    let mut current = 0;
    let (mut uga_exists, mut stdin_locked) = (BOOLEAN(0), BOOLEAN(0));
    // SAFETY: there are places for the results.
    unsafe {
        (control.GetMode)(
            control.as_ptr(),
            &raw mut current,
            &raw mut uga_exists,
            &raw mut stdin_locked,
        )
    }
    .ok()?;
    let new = if on {
        EfiConsoleControlScreenGraphics
    } else {
        EfiConsoleControlScreenText
    };
    if new == current {
        return Ok(());
    }

    log_wait();
    // SAFETY: this is one of the two modes that there are.
    let status = unsafe { (control.SetMode)(control.as_ptr(), new) };
    // Some firmware turns the cursor on.
    con_out().enable_cursor(false);
    status.ok()
}
