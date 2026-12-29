//! `src/boot/secure-boot.c`

use alloc::vec::Vec;
use core::ffi::c_void;
use core::ptr;

use crate::config::COLOR_NORMAL;
use crate::console::console_key_read;
use crate::efi::*;
use crate::efi_efivars::*;
use crate::efi_string::CStr16;
use crate::firmware::{Interface, locate_protocol, reset_system};
use crate::proto::file_io::File;
use crate::proto::security_arch::*;
use crate::runtime::Global;
use crate::util::{clear_screen, file_read, open_directory};
use crate::vmm::in_hypervisor;

/// Whether to put keys for Secure Boot into the firmware.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum secure_boot_enroll {
    /// No, and there is no entry in the menu either.
    Off,
    /// Only if the user chooses the entry.
    Manual,
    /// By itself where nothing can break, that is, in virtual machines.
    IfSafe,
    Force,
}

/// What comes afterwards.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum secure_boot_enroll_action {
    Reboot,
    Shutdown,
}

pub const ENROLL_TIMEOUT_HIDDEN: u64 = 0;
pub const ENROLL_TIMEOUT_DEFAULT: u64 = 15;
pub const ENROLL_TIMEOUT_MAX: u64 = u32::MAX as u64;

pub fn secure_boot_enroll_to_string(e: secure_boot_enroll) -> &'static str {
    match e {
        secure_boot_enroll::Off => "off",
        secure_boot_enroll::Manual => "manual",
        secure_boot_enroll::IfSafe => "if-safe",
        secure_boot_enroll::Force => "force",
    }
}

pub fn secure_boot_enroll_action_to_string(a: secure_boot_enroll_action) -> &'static str {
    match a {
        secure_boot_enroll_action::Reboot => "reboot",
        secure_boot_enroll_action::Shutdown => "shutdown",
    }
}

pub fn secure_boot_enabled() -> bool {
    efivar_get_boolean_u8(&EFI_GLOBAL_VARIABLE_GUID, u!("SecureBoot")).unwrap_or(false)
}

pub fn secure_boot_mode() -> SecureBootMode {
    let Ok(secure) = efivar_get_boolean_u8(&EFI_GLOBAL_VARIABLE_GUID, u!("SecureBoot")) else {
        return SecureBootMode::Unsupported;
    };
    // Older firmware does not have all of these.
    let global = |name| efivar_get_boolean_u8(&EFI_GLOBAL_VARIABLE_GUID, name).unwrap_or(false);
    let audit = global(u!("AuditMode"));
    let deployed = global(u!("DeployedMode"));
    let setup = global(u!("SetupMode"));
    let moksb = efivar_get_boolean_u8(&SHIM_LOCK_GUID, u!("MokSBStateRT")).unwrap_or(false);
    decode_secure_boot_mode(secure, audit, deployed, setup, moksb)
}

/// In custom mode the databases db, dbx, KEK and PK can be changed without a signature. As long as there is no PK that also works in standard
/// mode for the first three, but not for the PK itself. The user has to be there in person for custom mode, which OVMF only pretends to check.
fn custom_mode_enabled() -> bool {
    efivar_get_boolean_u8(&EFI_CUSTOM_MODE_ENABLE_GUID, u!("CustomMode")).unwrap_or(false)
}

fn set_custom_mode(enable: bool) -> Result {
    set_variable(
        &EFI_CUSTOM_MODE_ENABLE_GUID,
        u!("CustomMode"),
        EFI_VARIABLE_NON_VOLATILE | EFI_VARIABLE_BOOTSERVICE_ACCESS,
        &[enable.into()],
    )
}

/// Counts down until `timeout_sec` is over, or false if a key was pressed.
fn confirm_enroll(mut timeout_sec: u64) -> Result<bool> {
    printf!("Warning: Enrolling custom Secure Boot keys might soft-brick your machine!\n");
    loop {
        printf!("\rEnrolling in {timeout_sec}s, press any key to abort.");
        match console_key_read(1000 * 1000) {
            Err(EFI_NOT_READY) => {}
            Err(EFI_TIMEOUT) if timeout_sec == 0 => {
                printf!("\n");
                return Ok(true);
            }
            Err(EFI_TIMEOUT) => timeout_sec -= 1,
            Ok(_) => {
                printf!("\n");
                return Ok(false);
            }
            Err(err) => {
                printf!("\n");
                return Err(log_error_status!(
                    err,
                    "Error waiting for user input to enroll Secure Boot keys"
                ));
            }
        }
    }
}

/// Whether the file has no signature: a time (16 bytes) and the size of the certificate, which then is only its header and the type (24).
fn is_unsigned(auth: &[u8]) -> bool {
    auth.len() > 20
        && auth[16..]
            .first_chunk()
            .is_some_and(|size| u32::from_le_bytes(*size) <= 24)
}

/// Puts the keys in a directory into the firmware, and restarts the computer or turns it off. If that is not safe and not forced, or if the
/// user has aborted it, nothing happens and the result is `Ok`.
///
/// # Panics
///
/// If the firmware does neither.
#[expect(clippy::panic_in_result_fn, reason = "upstream has this assertion")]
pub fn secure_boot_enroll_at(
    root_dir: &File,
    path: &CStr16,
    force: bool,
    action: secure_boot_enroll_action,
    timeout_sec: u64,
) -> Result {
    clear_screen(COLOR_NORMAL);

    let is_safe = in_hypervisor();
    if !is_safe && !force {
        return Ok(());
    }

    printf!("Enrolling secure boot keys from directory: {path}\n");
    if !is_safe && timeout_sec != ENROLL_TIMEOUT_HIDDEN && !confirm_enroll(timeout_sec)? {
        return Ok(());
    }

    let dir = open_directory(root_dir, path)
        .map_err(|err| log_error_status!(err, "Failed to open keys directory {path}"))?;

    let sb_vars = [
        (u!("db"), &EFI_IMAGE_SECURITY_DATABASE_GUID, true),
        (u!("dbx"), &EFI_IMAGE_SECURITY_DATABASE_GUID, false),
        (u!("KEK"), &EFI_GLOBAL_VARIABLE_GUID, true),
        (u!("PK"), &EFI_GLOBAL_VARIABLE_GUID, true),
    ];
    // First read all of them. It would be bad to notice that one is missing when the others are there.
    let mut buffers: Vec<Option<Vec<u8>>> = Vec::new();
    for (name, _, required) in sb_vars {
        let filename = concat16!(name, ".auth");
        buffers.push(match file_read(&dir, &filename, 0, 0) {
            Ok(buffer) => Some(buffer),
            Err(err) if required => {
                return Err(log_error_status!(
                    err,
                    "Failed to read file {path}\\{filename}"
                ));
            }
            Err(_) => None,
        });
    }

    let pk = buffers.last().and_then(Option::as_deref);
    if pk.is_some_and(is_unsigned) {
        printf!("PK is not signed (need custom mode).\n");
        if !custom_mode_enabled() {
            set_custom_mode(true)
                .map_err(|err| log_error_status!(err, "Failed to enable custom mode"))?;
            printf!("Custom mode enabled.\n");
        }
    }

    for ((name, vendor, _), buffer) in sb_vars.iter().zip(&buffers) {
        if let Some(buffer) = buffer {
            let flags =
                EFI_VARIABLE_NON_VOLATILE | EFI_VARIABLE_TIME_BASED_AUTHENTICATED_WRITE_ACCESS;
            efivar_set_raw(vendor, name, buffer, flags).map_err(|err| {
                log_error_status!(err, "Failed to write {name} secure boot variable")
            })?;
        }
    }

    // Secure Boot is on now. But PCR 7 will be another one at the next boot, and the system should not see the old one.
    let (what, reset) = match action {
        secure_boot_enroll_action::Shutdown => ("powering off", EfiResetShutdown),
        secure_boot_enroll_action::Reboot => ("rebooting", EfiResetCold),
    };
    printf!("Custom Secure Boot keys successfully enrolled, {what} the system now!\n");
    // Time to read this
    let _ = console_key_read(2 * 1000 * 1000);
    reset_system(reset);
    #[expect(clippy::panic, reason = "upstream has this assertion")]
    {
        panic!("Code should not be reached");
    }
}

/// Decides whether an image is to be trusted. It gets its context, the path that LoadImage() was given, and the file, or nothing if the
/// firmware does not say what is in it.
pub type security_validator_t =
    unsafe fn(ctx: *const c_void, device_path: *const c_void, file_buffer: Option<&[u8]>) -> bool;

#[derive(Clone, Copy)]
struct SecurityOverride {
    validator: security_validator_t,
    validator_ctx: *const c_void,
    security: Option<(
        Interface<EFI_SECURITY_ARCH_PROTOCOL>,
        EFI_SECURITY_FILE_AUTHENTICATION_STATE,
    )>,
    security2: Option<(
        Interface<EFI_SECURITY2_ARCH_PROTOCOL>,
        EFI_SECURITY2_FILE_AUTHENTICATION,
    )>,
}

static SECURITY_OVERRIDE: Global<Option<SecurityOverride>> = Global::new(None);

unsafe extern "efiapi" fn security_hook(
    _this: *const EFI_SECURITY_ARCH_PROTOCOL,
    authentication_status: u32,
    file: *const c_void,
) -> EFI_STATUS {
    let Some(o) = SECURITY_OVERRIDE.get() else {
        return EFI_ACCESS_DENIED;
    };
    // SAFETY: both are from install_security_override(), and the path is from the firmware.
    if unsafe { (o.validator)(o.validator_ctx, file, None) } {
        return EFI_SUCCESS;
    }
    match o.security {
        // SAFETY: the call that would have been made without us.
        Some((security, original)) => unsafe {
            original(security.as_ptr(), authentication_status, file)
        },
        None => EFI_ACCESS_DENIED,
    }
}

unsafe extern "efiapi" fn security2_hook(
    _this: *const EFI_SECURITY2_ARCH_PROTOCOL,
    device_path: *const c_void,
    file_buffer: *mut c_void,
    file_size: usize,
    boot_policy: BOOLEAN,
) -> EFI_STATUS {
    let Some(o) = SECURITY_OVERRIDE.get() else {
        return EFI_ACCESS_DENIED;
    };
    let file = (!file_buffer.is_null()).then(|| {
        // SAFETY: the firmware has read the file into it.
        unsafe { core::slice::from_raw_parts(file_buffer.cast::<u8>().cast_const(), file_size) }
    });
    // SAFETY: both are from install_security_override(), and the path is from the firmware.
    if unsafe { (o.validator)(o.validator_ctx, device_path, file) } {
        return EFI_SUCCESS;
    }
    match o.security2 {
        // SAFETY: the call that would have been made without us.
        Some((security2, original)) => unsafe {
            original(
                security2.as_ptr(),
                device_path,
                file_buffer,
                file_size,
                boot_policy,
            )
        },
        None => EFI_ACCESS_DENIED,
    }
}

/// Lets `validator` decide about images that LoadImage() is given, before the firmware does. Without Secure Boot nothing happens. Call
/// [`uninstall_security_override`] right after LoadImage().
///
/// The protocols belong to the firmware, and nobody has said that they can be changed. But there is no other way to load an image that shim
/// trusts and the firmware does not, short of a loader of our own. Installing other ones does not help, some firmware goes on using these.
/// As soon as no shim before version 16 has to be supported this can go away.
///
/// # Safety
///
/// `validator_ctx` is what `validator` expects until the end.
pub unsafe fn install_security_override(
    validator: security_validator_t,
    validator_ctx: *const c_void,
) {
    if !secure_boot_enabled() {
        return;
    }
    let security = locate_protocol::<EFI_SECURITY_ARCH_PROTOCOL>()
        .ok()
        .map(|s| (s, s.FileAuthenticationState));
    let security2 = locate_protocol::<EFI_SECURITY2_ARCH_PROTOCOL>()
        .ok()
        .map(|s| (s, s.FileAuthentication));
    SECURITY_OVERRIDE.set(Some(SecurityOverride {
        validator,
        validator_ctx,
        security,
        security2,
    }));
    if let Some((s, _)) = security {
        set_hook(s, security_hook);
    }
    if let Some((s, _)) = security2 {
        set_hook2(s, security2_hook);
    }
}

fn set_hook(
    security: Interface<EFI_SECURITY_ARCH_PROTOCOL>,
    hook: EFI_SECURITY_FILE_AUTHENTICATION_STATE,
) {
    // SAFETY: the table has nothing but this function.
    unsafe { ptr::write_volatile(security.as_ptr().cast(), hook) };
}

fn set_hook2(
    security2: Interface<EFI_SECURITY2_ARCH_PROTOCOL>,
    hook: EFI_SECURITY2_FILE_AUTHENTICATION,
) {
    // SAFETY: the table has nothing but this function.
    unsafe { ptr::write_volatile(security2.as_ptr().cast(), hook) };
}

/// Whether the firmware has both protocols.
pub fn security_override_available() -> bool {
    locate_protocol::<EFI_SECURITY_ARCH_PROTOCOL>().is_ok()
        && locate_protocol::<EFI_SECURITY2_ARCH_PROTOCOL>().is_ok()
}

/// Gives the firmware its functions back.
pub fn uninstall_security_override() {
    let Some(o) = SECURITY_OVERRIDE.get() else {
        return;
    };
    if let Some((s, original)) = o.security {
        set_hook(s, original);
    }
    if let Some((s, original)) = o.security2 {
        set_hook2(s, original);
    }
    SECURITY_OVERRIDE.set(None);
}
