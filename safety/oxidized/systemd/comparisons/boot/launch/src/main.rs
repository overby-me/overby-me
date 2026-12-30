//! Starts a program of another disk as `\launch.txt` says, and prints what it leaves behind if it returns: like ../../kernel.c, in lines
//! `@KEY VALUE` on a port of QEMU. A line of the file is `KEY=VALUE`:
//!
//! - `var=NAME:ATTRIBUTES:HEX`, `var-global=`: sets a variable of systemd-boot, or one of the firmware
//! - `shim=old`, `new`, `refuses`: pretends that shim is there. `old` trusts everything, `new` has a `LoadImage()` of its own
//! - `initrd=PATH`, `fwdtb=PATH`: files next to this one for the protocol for initrds, and for the device tree of the firmware
//! - `fixup=N`: a firmware that fixes device trees. 1 changes a byte, 2 wants more memory first, 3 fails, 4 always wants more memory
//! - `image=PATH`: what to start, or `url=URL` for HTTP boot
//! - `options=TEXT`, `options-hex=HEX`, `no-path=1`, `no-device=1`: what the program is told about itself
#![no_std]
#![no_main]

extern crate alloc;

use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use alloc::{format, vec::IntoIter};
use boot::device_path_util::{device_path_to_str, make_file_device_path, make_url_device_path};
use boot::devicetree::firmware_devicetree_exists;
use boot::drivers::reconnect_all_drivers;
use boot::efi::*;
use boot::efi_efivars::{LOADER_GUID, efivar_get_raw_full, set_variable};
use boot::efi_string::*;
use boot::firmware::*;
use boot::initrd::{initrd_read_previous, initrd_register};
use boot::proto::dt_fixup::*;
use boot::proto::file_io::EFI_SIMPLE_FILE_SYSTEM_PROTOCOL;
use boot::proto::load_file::EFI_LOAD_FILE_PROTOCOL;
use boot::proto::loaded_image::LoadedImage;
use boot::proto::tcg::EFI_TCG2_PROTOCOL;
use boot::random_seed::LINUX_EFI_RANDOM_SEED_TABLE_GUID;
use boot::runtime::{BS, Global, RT};
use boot::u;
use boot::util::*;
use core::ffi::c_void;
use core::ptr;

/// `isa-debugcon` of QEMU
const PORT: u16 = 0x502;

fn say(line: &str) {
    for byte in line.bytes().chain([b'\n']) {
        // SAFETY: nothing but QEMU listens there.
        unsafe { core::arch::asm!("out dx, al", in("dx") PORT, in("al") byte) };
    }
}

fn hex(data: &[u8]) -> String {
    data.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex(text: &[u8]) -> Vec<u8> {
    let digits = core::str::from_utf8(text).unwrap();
    (0..digits.len() / 2)
        .map(|i| u8::from_str_radix(&digits[2 * i..2 * i + 2], 16).unwrap())
        .collect()
}

/// Memory of the firmware, which stays.
///
/// # Safety
///
/// There are `size` bytes, which nobody changes.
unsafe fn bytes(address: *const u8, size: usize) -> &'static [u8] {
    // SAFETY: the caller promises it.
    unsafe { core::slice::from_raw_parts(address, size) }
}

unsafe extern "sysv64" fn trusts(buffer: *const c_void, size: u32) -> EFI_STATUS {
    // SAFETY: that is how shim is called.
    let image = unsafe { bytes(buffer.cast(), size as usize) };
    say(&format!("@shim-trusts {}", kind_of(image)));
    EFI_SUCCESS
}

unsafe extern "sysv64" fn refuses(buffer: *const c_void, size: u32) -> EFI_STATUS {
    // SAFETY: as above.
    let image = unsafe { bytes(buffer.cast(), size as usize) };
    say(&format!("@shim-refuses {}", kind_of(image)));
    EFI_ACCESS_DENIED
}

/// Which file it is. The size of a stub is not the same for upstream's and ours.
fn kind_of(image: &[u8]) -> &'static str {
    let has = |name: &[u8]| {
        image[..image.len().min(4096 * 2)]
            .windows(name.len())
            .any(|w| w == name)
    };
    match () {
        () if has(b".linux") => "a unified kernel image",
        () if has(b".sdmagic") => "a program or an addon of systemd",
        () => "another program",
    }
}

fn install_protocol(guid: &'static EFI_GUID, interface: *const c_void) {
    let mut handle = EFI_HANDLE::NULL;
    // SAFETY: a list of one protocol, whose interface is static.
    let status = unsafe {
        (BS().InstallMultipleProtocolInterfaces)(
            &raw mut handle,
            ptr::from_ref(guid),
            interface,
            ptr::null::<c_void>(),
        )
    };
    assert_eq!(status, EFI_SUCCESS, "cannot install a protocol");
}

type Verify = unsafe extern "sysv64" fn(*const c_void, u32) -> EFI_STATUS;

fn pretend_shim(mode: &[u8]) {
    // It has more functions, which nobody calls.
    static TRUSTS: [Verify; 3] = [trusts; 3];
    static REFUSES: [Verify; 3] = [refuses; 3];
    static LOCK: EFI_GUID = SHIM_LOCK_GUID;
    static IMAGE_LOADER: EFI_GUID = EFI_GUID::new(
        0x1f492041,
        0xfadb,
        0x4e59,
        [0x9e, 0x57, 0x7c, 0xaf, 0xe7, 0x3a, 0x55, 0xab],
    );
    let lock = if mode == b"refuses" {
        &REFUSES
    } else {
        &TRUSTS
    };
    install_protocol(&LOCK, lock.as_ptr().cast());
    if mode == b"new" {
        install_protocol(&IMAGE_LOADER, lock.as_ptr().cast());
    }
}

static FIXUP_MODE: Global<u64> = Global::new(0);
static FIXUP_CALLS: Global<u32> = Global::new(0);

unsafe extern "efiapi" fn fixup(
    _this: *mut EFI_DT_FIXUP_PROTOCOL,
    fdt: *mut c_void,
    size: *mut usize,
    flags: u32,
) -> EFI_STATUS {
    let (mode, calls) = (FIXUP_MODE.get(), FIXUP_CALLS.get() + 1);
    FIXUP_CALLS.set(calls);
    // SAFETY: the caller has a device tree with this size, which has a header at least.
    unsafe {
        say(&format!("@fixup {calls} size {} flags {flags}", *size));
        match mode {
            3 => return EFI_DEVICE_ERROR,
            2 | 4 if mode == 4 || calls == 1 => {
                *size += 4096;
                return EFI_BUFFER_TOO_SMALL;
            }
            _ => *fdt.cast::<u8>().add(60) ^= calls as u8,
        }
    }
    EFI_SUCCESS
}

fn pretend_fixup(mode: &[u8]) {
    static FIXUP: EFI_DT_FIXUP_PROTOCOL = EFI_DT_FIXUP_PROTOCOL {
        Revision: 0x10000,
        Fixup: fixup,
    };
    static GUID: EFI_GUID = <EFI_DT_FIXUP_PROTOCOL as Protocol>::GUID;
    FIXUP_MODE.set(parse_number(mode).unwrap());
    install_protocol(&GUID, (&raw const FIXUP).cast());
}

fn set(guid: &EFI_GUID, value: &[u8]) {
    let fields: Vec<&[u8]> = value.splitn(3, |c| *c == b':').collect();
    let attributes = parse_number(fields[1]).unwrap() as u32;
    let name = xstr8_to_16(fields[0]);
    if let Err(err) = set_variable(guid, &name, attributes, &unhex(fields[2])) {
        say(&format!("@launch-var {name}: {err}"));
    }
}

/// The variables of systemd-boot and shim, and what they change in those of the firmware.
fn say_variables() {
    type Next = unsafe extern "efiapi" fn(*mut usize, *mut u16, *mut EFI_GUID) -> EFI_STATUS;
    const OF_THE_FIRMWARE: [&str; 5] = [
        "BootNext",
        "OsIndications",
        "SetupMode",
        "SecureBoot",
        "CustomMode",
    ];
    // SAFETY: this is the type in the specification.
    let next = unsafe { core::mem::transmute::<_, Next>(RT().GetNextVariableName) };
    let mut name = vec![0; 1024];
    let mut guid = EFI_GUID::default();
    loop {
        let mut size = name.len() * 2;
        // SAFETY: the buffer has this size, and what is in it is from the call before.
        if unsafe { next(&raw mut size, name.as_mut_ptr(), &raw mut guid) } != EFI_SUCCESS {
            return;
        }
        let name = CString16::from_units(&name);
        let text = format!("{name}");
        if [LOADER_GUID, SHIM_LOCK_GUID].contains(&guid) || OF_THE_FIRMWARE.contains(&&*text) {
            match efivar_get_raw_full(&guid, &name) {
                Ok((data, attributes)) => {
                    say(&format!("@var {text} {attributes:x} {}", hex(&data)))
                }
                Err(err) => say(&format!("@var {text} {err}")),
            }
        }
    }
}

fn say_event_log() {
    type GetEventLog = unsafe extern "efiapi" fn(
        *mut EFI_TCG2_PROTOCOL,
        u32,
        *mut u64,
        *mut u64,
        *mut u8,
    ) -> EFI_STATUS;
    const TCG_2: u32 = 2;
    let Ok(tcg) = locate_protocol::<EFI_TCG2_PROTOCOL>() else {
        return;
    };
    // SAFETY: this is the type in the specification.
    let get = unsafe { core::mem::transmute::<_, GetEventLog>(tcg.GetEventLog) };
    let (mut first, mut last, mut truncated) = (0, 0, 0);
    // SAFETY: there is a place for each result.
    let status = unsafe {
        get(
            tcg.as_ptr(),
            TCG_2,
            &raw mut first,
            &raw mut last,
            &raw mut truncated,
        )
    };
    if status != EFI_SUCCESS || first == 0 {
        return;
    }
    // Behind the header of the last event come its digests, the size of the event, and the event.
    let number = |at: u64, n: usize| {
        // SAFETY: the firmware says that an event is there.
        let b = unsafe { bytes(at as *const u8, n) };
        b.iter().rev().fold(0, |sum, b| sum << 8 | u64::from(*b))
    };
    let mut end = last + 12;
    for _ in 0..number(last + 8, 4) {
        end += 2 + match number(end, 2) {
            0x4 => 20,
            0xc => 48,
            0xd => 64,
            _ => 32,
        };
    }
    end += 4 + number(end, 4);
    // SAFETY: from the first event to the end of the last one.
    let log = unsafe { bytes(first as *const u8, (end - first) as usize) };
    say(&format!("@log {}", hex(log)));
}

fn say_tables() {
    let seed = find_configuration_table(&LINUX_EFI_RANDOM_SEED_TABLE_GUID).cast::<u32>();
    if !seed.is_null() {
        // SAFETY: the size, and then the seed
        let seed = unsafe { bytes(seed.add(1).cast(), seed.read() as usize) };
        say(&format!("@seed {}", hex(seed)));
    }
    if firmware_devicetree_exists() {
        let dtb = find_configuration_table(&EFI_DTB_TABLE_GUID).cast::<u8>();
        // SAFETY: a device tree begins with a magic number and its size.
        let size = unsafe { bytes(dtb.add(4), 4) };
        let size = u32::from_be_bytes(size.try_into().unwrap());
        // SAFETY: as above.
        let dtb = unsafe { bytes(dtb, size as usize) };
        say(&format!("@dtb {}", hex(dtb)));
    }
}

/// The path of a file on a disk that is not our own one.
fn find_image(me: LoadedImage, path: &CStr16) -> Option<boot::device_path_util::DevicePathBuf> {
    let _ = reconnect_all_drivers();
    locate_handles::<EFI_SIMPLE_FILE_SYSTEM_PROTOCOL>()
        .ok()?
        .into_iter()
        .filter(|h| *h != me.DeviceHandle)
        .find(|h| open_volume(*h).is_ok_and(|root| root.open(path, 1, 0).is_ok()))
        .and_then(|h| make_file_device_path(h, path).ok())
}

/// Lets the network device download something. If that is the image of a disk, the path is that of the default loader on it.
fn download(url: &CStr16) -> Option<boot::device_path_util::DevicePathBuf> {
    let path = make_url_device_path(url).ok()?;
    for _ in 0..3 {
        let _ = reconnect_all_drivers();
    }
    let devices: IntoIter<EFI_HANDLE> =
        locate_handles::<EFI_LOAD_FILE_PROTOCOL>().ok()?.into_iter();
    for device in devices {
        let Ok(load_file) = handle_protocol::<EFI_LOAD_FILE_PROTOCOL>(device) else {
            continue;
        };
        let mut size = 0;
        let load = |size: &mut usize, buffer| {
            // SAFETY: the path has an end, and the buffer the size that the call before has asked for.
            unsafe {
                (load_file.LoadFile)(load_file.as_ptr(), path.as_ptr(), true.into(), size, buffer)
            }
        };
        match load(&mut size, ptr::null_mut()) {
            EFI_SUCCESS | EFI_BUFFER_TOO_SMALL => return handle_device_path(device).ok(),
            // Now the firmware makes a RAM disk of it, which stays.
            EFI_WARN_FILE_SYSTEM => {
                let buffer = vec![0u8; size].leak();
                assert_eq!(
                    load(&mut size, buffer.as_mut_ptr().cast()),
                    EFI_WARN_FILE_SYSTEM,
                    "cannot download {url}"
                );
                let _ = reconnect_all_drivers();
                return locate_handles::<EFI_SIMPLE_FILE_SYSTEM_PROTOCOL>()
                    .ok()?
                    .into_iter()
                    .find_map(|h| {
                        let text = device_path_to_str(&handle_device_path(h).ok()?).ok()?;
                        format!("{text}").contains("Uri(").then(|| {
                            make_file_device_path(h, u!("\\EFI\\BOOT\\BOOTX64.EFI")).ok()
                        })?
                    });
            }
            _ => {}
        }
    }
    None
}

fn run(image: EFI_HANDLE) -> Result {
    let me = LoadedImage::of(image)?;
    let root = open_volume(me.DeviceHandle)?;
    let script = file_read(&root, u!("\\launch.txt"), 0, 0)?;
    let file = |name: &[u8]| file_read(&root, &xstr8_to_16(name), 0, 0).unwrap();

    say("@@LAUNCH");
    let (mut path, mut options, mut initrd) = (None, None, Vec::new());
    let (mut boot_policy, mut no_path, mut no_device) = (false, false, false);
    let mut pos = 0;
    while let Some((key, value)) = line_get_key_value(&script, b"=", &mut pos) {
        match key {
            b"var" => set(&LOADER_GUID, value),
            b"var-global" => set(&EFI_GLOBAL_VARIABLE_GUID, value),
            b"shim" => pretend_shim(value),
            b"fixup" => pretend_fixup(value),
            b"initrd" => initrd = file(value),
            b"fwdtb" => {
                // In words, so that it is aligned
                let dtb: Vec<u64> = file(value)
                    .chunks(8)
                    .map(|c| {
                        let mut word = [0; 8];
                        word[..c.len()].copy_from_slice(c);
                        u64::from_le_bytes(word)
                    })
                    .collect();
                // SAFETY: it stays.
                unsafe {
                    install_configuration_table(&EFI_DTB_TABLE_GUID, dtb.leak().as_mut_ptr().cast())
                }?;
            }
            b"image" => path = find_image(me, &xstr8_to_16(value)),
            b"url" => {
                path = download(&xstr8_to_16(value));
                boot_policy = true;
            }
            b"options" => options = Some(xstr8_to_16(value).as_bytes_with_nul().to_vec()),
            b"options-hex" => options = Some(unhex(value)),
            b"no-path" => no_path = true,
            b"no-device" => no_device = true,
            _ => panic!("line {} of launch.txt is wrong", Str8(key)),
        }
    }

    let registered = initrd_register(&initrd)?;
    match path
        .ok_or(EFI_NOT_FOUND)
        .and_then(|p| load_image(boot_policy, image, &p, None))
    {
        Err(err) => say(&format!("@launch-load {err}")),
        Ok(program) => {
            LoadedImage::of(program.handle())?.change(|i| {
                if let Some(o) = &options {
                    i.LoadOptions = o.as_ptr().cast();
                    i.LoadOptionsSize = o.len() as u32;
                }
                if no_path {
                    i.FilePath = ptr::null();
                }
                if no_device {
                    i.DeviceHandle = EFI_HANDLE::NULL;
                }
            });
            let status = start_image(program.handle());
            say(&format!("@launch-status {status}"));
            match initrd_read_previous() {
                Ok(left) => say(&format!("@launch-initrd {}", left.len())),
                Err(err) => say(&format!("@launch-initrd {err}")),
            }
        }
    }
    drop(registered);
    say_tables();
    say_variables();
    say_event_log();
    say("@@END");
    reset_system(EfiResetShutdown);
    Ok(())
}

/// The entry point of the program.
///
/// # Safety
///
/// The firmware calls it.
#[unsafe(no_mangle)]
pub unsafe extern "efiapi" fn efi_main(
    image: EFI_HANDLE,
    table: *mut EFI_SYSTEM_TABLE,
) -> EFI_STATUS {
    // SAFETY: the parameters are those of the firmware.
    unsafe { boot::runtime::efi_main(image, table, run) }
}
