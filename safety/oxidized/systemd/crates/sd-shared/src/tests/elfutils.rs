//! Compares with elfutils: `parse_elf()` as upstream has it, on top of libdw.so.1 and libelf.so.1 in the
//! directory `$ELFUTILS`. `$CORE_DUMPS` is a directory that `crates/sd-elf/tests/make-core-dumps.nu` has made, or any other with
//! core files, NAME.core. NAME.exe is a link to the program, if anybody knows it. `$N` damaged copies are compared as well.

use std::collections::BTreeSet;
use std::ffi::{CStr, CString, c_char, c_int, c_long, c_uint, c_void};
use std::fmt::Write as _;
use std::fs::File;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd};
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use std::sync::OnceLock;

use nix::unistd::{Whence, lseek};
use sd_basic::dlfcn_util::Library;
use sd_basic::escape::cescape;
use sd_basic::json::{Value, json};
use sd_basic::log::LOG_ERR;
use sd_basic::path_util::empty_or_root;
use sd_basic::{Errno, Result, log_error, log_error_errno, log_warning, log_warning_errno};
use sd_varlink::json::{Builder, Kind, merge_object};

use super::{
    ELF_NOTE_DLOPEN_TYPE, ELF_PACKAGE_METADATA_ID, ElfObject, ElfObjectWants,
    build_package_reference, parse_json,
};
use crate::log_full_synthetic;

const FRAMES_MAX: u32 = 64;
const THREADS_MAX: u32 = 64;

const DWARF_CB_OK: c_int = 0;
const DWARF_CB_ABORT: c_int = 1;
const DW_TAG_ENTRY_POINT: c_int = 0x03;
const DW_TAG_INLINED_SUBROUTINE: c_int = 0x1d;
const DW_TAG_SUBPROGRAM: c_int = 0x2e;
const DW_AT_LINKAGE_NAME: c_uint = 0x6e;
const DW_AT_MIPS_LINKAGE_NAME: c_uint = 0x2007;
const ELF_C_READ_MMAP: c_int = 8;
const ELF_T_NHDR: c_int = 19;
const EV_CURRENT: c_uint = 1;
const ET_CORE: u16 = 4;

macro_rules! opaque {
    ($($name:ident),+) => { $(#[repr(C)] pub struct $name([u8; 0]);)+ };
}
opaque!(
    Dwfl,
    DwflModule,
    DwflThread,
    DwflFrame,
    Elf,
    DwarfCu,
    DwarfAbbrev
);

#[repr(C)]
pub struct DwarfDie {
    addr: *mut c_void,
    cu: *mut DwarfCu,
    abbrev: *mut DwarfAbbrev,
    padding: c_long,
}

#[repr(C)]
pub struct DwarfAttribute {
    code: c_uint,
    form: c_uint,
    valp: *mut u8,
    cu: *mut DwarfCu,
}

#[repr(C)]
pub struct ElfData {
    buf: *mut c_void,
    kind: c_int,
    version: c_uint,
    size: usize,
    off: i64,
    align: usize,
}

type FindElf = unsafe extern "C" fn(
    *mut DwflModule,
    *mut *mut c_void,
    *const c_char,
    u64,
    *mut *mut c_char,
    *mut *mut Elf,
) -> c_int;
type FindDebuginfo = unsafe extern "C" fn(
    *mut DwflModule,
    *mut *mut c_void,
    *const c_char,
    u64,
    *const c_char,
    *const c_char,
    u32,
    *mut *mut c_char,
) -> c_int;
type SectionAddress = unsafe extern "C" fn(
    *mut DwflModule,
    *mut *mut c_void,
    *const c_char,
    u64,
    *const c_char,
    u32,
    *const libc::Elf64_Shdr,
    *mut u64,
) -> c_int;
type ModuleCallback = unsafe extern "C" fn(
    *mut DwflModule,
    *mut *mut c_void,
    *const c_char,
    u64,
    *mut c_void,
) -> c_int;
type FrameCallback = unsafe extern "C" fn(*mut DwflFrame, *mut c_void) -> c_int;
type ThreadCallback = unsafe extern "C" fn(*mut DwflThread, *mut c_void) -> c_int;

#[repr(C)]
pub struct DwflCallbacks {
    find_elf: FindElf,
    find_debuginfo: FindDebuginfo,
    section_address: SectionAddress,
    debuginfo_path: *mut *mut c_char,
}

macro_rules! library {
    (struct $library:ident($soname:literal) { $($name:ident: fn($($arg:ty),* $(,)?) $(-> $ret:ty)?,)+ }) => {
        pub struct $library { $($name: unsafe extern "C" fn($($arg),*) $(-> $ret)?),+ }

        impl $library {
            /// Panics instead of skipping, since the tests are only run on demand.
            fn get() -> &'static Self {
                static CELL: OnceLock<$library> = OnceLock::new();
                CELL.get_or_init(|| {
                    let library = open($soname);
                    Self { $($name: {
                        let p = library.symbol(stringify!($name), LOG_ERR).unwrap();
                        // SAFETY: the declarations are those that systemd has used.
                        unsafe { std::mem::transmute::<*mut c_void, unsafe extern "C" fn($($arg),*) $(-> $ret)?>(p) }
                    }),+ }
                })
            }
        }
    };
}

fn open(name: &str) -> Library {
    let directory = std::env::var("ELFUTILS").expect("$ELFUTILS is not set");
    Library::open_verbose(&format!("{directory}/{name}"), LOG_ERR).unwrap()
}

library! {
    struct LibDw("libdw.so.1") {
        dwarf_getscopes: fn(*mut DwarfDie, u64, *mut *mut DwarfDie) -> c_int,
        dwarf_tag: fn(*mut DwarfDie) -> c_int,
        dwarf_attr_integrate: fn(*mut DwarfDie, c_uint, *mut DwarfAttribute) -> *mut DwarfAttribute,
        dwarf_formstring: fn(*mut DwarfAttribute) -> *const c_char,
        dwarf_diename: fn(*mut DwarfDie) -> *const c_char,
        dwelf_elf_gnu_build_id: fn(*mut Elf, *mut *const c_void) -> isize,
        dwelf_elf_e_machine_string: fn(c_int) -> *const c_char,
        dwfl_addrmodule: fn(*mut Dwfl, u64) -> *mut DwflModule,
        dwfl_frame_pc: fn(*mut DwflFrame, *mut u64, *mut bool) -> bool,
        dwfl_module_addrdie: fn(*mut DwflModule, u64, *mut u64) -> *mut DwarfDie,
        dwfl_module_addrname: fn(*mut DwflModule, u64) -> *const c_char,
        dwfl_module_info: fn(*mut DwflModule, *mut *mut *mut c_void, *mut u64, *mut u64, *mut u64, *mut u64,
                             *mut *const c_char, *mut *const c_char) -> *const c_char,
        dwfl_module_build_id: fn(*mut DwflModule, *mut *const u8, *mut u64) -> c_int,
        dwfl_module_getelf: fn(*mut DwflModule, *mut u64) -> *mut Elf,
        dwfl_begin: fn(*const DwflCallbacks) -> *mut Dwfl,
        dwfl_set_sysroot: fn(*mut Dwfl, *const c_char) -> c_int,
        dwfl_core_file_report: fn(*mut Dwfl, *mut Elf, *const c_char) -> c_int,
        dwfl_report_end: fn(*mut Dwfl, *mut c_void, *mut c_void) -> c_int,
        dwfl_getmodules: fn(*mut Dwfl, ModuleCallback, *mut c_void, isize) -> isize,
        dwfl_core_file_attach: fn(*mut Dwfl, *mut Elf) -> c_int,
        dwfl_end: fn(*mut Dwfl),
        dwfl_errmsg: fn(c_int) -> *const c_char,
        dwfl_errno: fn() -> c_int,
        dwfl_build_id_find_elf: fn(*mut DwflModule, *mut *mut c_void, *const c_char, u64,
                                   *mut *mut c_char, *mut *mut Elf) -> c_int,
        dwfl_standard_find_debuginfo: fn(*mut DwflModule, *mut *mut c_void, *const c_char, u64, *const c_char,
                                         *const c_char, u32, *mut *mut c_char) -> c_int,
        dwfl_thread_tid: fn(*mut DwflThread) -> libc::pid_t,
        dwfl_thread_getframes: fn(*mut DwflThread, FrameCallback, *mut c_void) -> c_int,
        dwfl_getthreads: fn(*mut Dwfl, ThreadCallback, *mut c_void) -> c_int,
        dwfl_offline_section_address: fn(*mut DwflModule, *mut *mut c_void, *const c_char, u64, *const c_char,
                                         u32, *const libc::Elf64_Shdr, *mut u64) -> c_int,
    }
}

library! {
    struct LibElf("libelf.so.1") {
        elf_begin: fn(c_int, c_int, *mut Elf) -> *mut Elf,
        elf_end: fn(*mut Elf) -> c_int,
        elf_getphdrnum: fn(*mut Elf, *mut usize) -> c_int,
        elf_getdata_rawchunk: fn(*mut Elf, i64, usize, c_int) -> *mut ElfData,
        elf_errmsg: fn(c_int) -> *const c_char,
        elf_errno: fn() -> c_int,
        elf_memory: fn(*mut c_char, usize) -> *mut Elf,
        elf_version: fn(c_uint) -> c_uint,
        gelf_getehdr: fn(*mut Elf, *mut libc::Elf64_Ehdr) -> *mut libc::Elf64_Ehdr,
        gelf_getphdr: fn(*mut Elf, c_int, *mut libc::Elf64_Phdr) -> *mut libc::Elf64_Phdr,
        gelf_getnote: fn(*mut ElfData, usize, *mut Nhdr, *mut usize, *mut usize) -> usize,
    }
}

#[repr(C)]
#[derive(Default)]
pub struct Nhdr {
    namesz: u32,
    descsz: u32,
    kind: u32,
}

/// # Safety
/// `p` is NULL or a string that outlives the call.
unsafe fn string(p: *const c_char) -> Option<String> {
    // SAFETY: as the caller promises.
    (!p.is_null()).then(|| unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned())
}

struct ElfHandle(&'static LibElf, *mut Elf);

impl Drop for ElfHandle {
    fn drop(&mut self) {
        // SAFETY: the handle is ours.
        unsafe { (self.0.elf_end)(self.1) };
    }
}

struct DwflHandle(&'static LibDw, *mut Dwfl);

impl Drop for DwflHandle {
    fn drop(&mut self) {
        // SAFETY: the handle is ours.
        unsafe { (self.0.dwfl_end)(self.1) };
    }
}

struct StackContext {
    dw: &'static LibDw,
    libelf: &'static LibElf,
    /// What is written for people to read, if anybody wants it.
    m: Option<String>,
    dwfl: Option<DwflHandle>,
    elf: Option<ElfHandle>,
    n_thread: u32,
    n_frame: u32,
    package_metadata: Value,
    dlopen_metadata: Option<Vec<Value>>,
    modules: BTreeSet<String>,
}

impl StackContext {
    fn new(want: ElfObjectWants) -> Result<Self> {
        Ok(Self {
            dw: LibDw::get(),
            libelf: LibElf::get(),
            m: want.contains(ElfObjectWants::TEXT).then(String::new),
            dwfl: None,
            elf: None,
            n_thread: 0,
            n_frame: 0,
            package_metadata: Value::NULL,
            dlopen_metadata: want
                .contains(ElfObjectWants::DLOPEN_METADATA)
                .then(Vec::new),
            modules: BTreeSet::new(),
        })
    }

    fn elf(&self) -> *mut Elf {
        self.elf.as_ref().map_or(null_mut(), |e| e.1)
    }

    fn dwfl(&self) -> *mut Dwfl {
        self.dwfl.as_ref().map_or(null_mut(), |d| d.1)
    }

    fn print(&mut self, args: std::fmt::Arguments<'_>) {
        if let Some(m) = &mut self.m {
            let _ = m.write_fmt(args);
        }
    }

    fn elf_errmsg(&self, error: Option<c_int>) -> String {
        let error = error.unwrap_or_else(|| {
            // SAFETY: only returns a number.
            unsafe { (self.libelf.elf_errno)() }
        });
        // SAFETY: any number will do.
        let message = unsafe { (self.libelf.elf_errmsg)(error) };
        // SAFETY: the library returns NULL or a string of its own.
        unsafe { string(message) }.unwrap_or_default()
    }

    fn dwfl_errmsg(&self) -> String {
        // SAFETY: only returns a number.
        let error = unsafe { (self.dw.dwfl_errno)() };
        // SAFETY: any number will do.
        let message = unsafe { (self.dw.dwfl_errmsg)(error) };
        // SAFETY: the library returns NULL or a string of its own.
        unsafe { string(message) }.unwrap_or_default()
    }
}

/// The name of the innermost function at `pc` according to the debug information. If there are only
/// limited unwind tables there is none, and the symbol table has to do.
///
/// # Safety
/// `module` is a module of the Dwfl handle that is being worked on.
#[expect(
    clippy::multiple_unsafe_ops_per_block,
    reason = "each step is a call into libdw with what the one before it returned"
)]
unsafe fn symbol_name(dw: &LibDw, module: *mut DwflModule, pc_adjusted: u64) -> Option<String> {
    // SAFETY: the calls are made as libdw.h documents them, and the scopes are freed as it asks for.
    unsafe {
        let mut bias = 0;
        let cudie = (dw.dwfl_module_addrdie)(module, pc_adjusted, &raw mut bias);
        let mut symbol = None;
        if !cudie.is_null() {
            let mut scopes = null_mut();
            let n = (dw.dwarf_getscopes)(cudie, pc_adjusted.wrapping_sub(bias), &raw mut scopes);
            for i in 0..usize::try_from(n).unwrap_or(0) {
                let s = scopes.add(i);
                if !matches!(
                    (dw.dwarf_tag)(s),
                    DW_TAG_SUBPROGRAM | DW_TAG_INLINED_SUBROUTINE | DW_TAG_ENTRY_POINT
                ) {
                    continue;
                }
                let mut space = std::mem::zeroed();
                let mut a = (dw.dwarf_attr_integrate)(s, DW_AT_MIPS_LINKAGE_NAME, &raw mut space);
                if a.is_null() {
                    a = (dw.dwarf_attr_integrate)(s, DW_AT_LINKAGE_NAME, &raw mut space);
                }
                if !a.is_null() {
                    symbol = string((dw.dwarf_formstring)(a));
                }
                symbol = symbol.or_else(|| string((dw.dwarf_diename)(s)));
                if symbol.is_some() {
                    break;
                }
            }
            libc::free(scopes.cast());
        }
        symbol.or_else(|| string((dw.dwfl_module_addrname)(module, pc_adjusted)))
    }
}

unsafe extern "C" fn frame_callback(frame: *mut DwflFrame, userdata: *mut c_void) -> c_int {
    // SAFETY: thread_callback() passes the context, and nobody else uses it meanwhile.
    let c = unsafe { &mut *userdata.cast::<StackContext>() };
    let dw = c.dw;
    if c.n_frame >= FRAMES_MAX {
        return DWARF_CB_ABORT;
    }

    let (mut pc, mut is_activation) = (0, false);
    // SAFETY: the frame is valid during the callback.
    if !unsafe { (dw.dwfl_frame_pc)(frame, &raw mut pc, &raw mut is_activation) } {
        return DWARF_CB_ABORT;
    }
    // The return address may be in the next function already, if the call was the last instruction.
    let pc_adjusted = pc.wrapping_sub(u64::from(!is_activation));

    let (mut symbol, mut fname, mut module_offset) = (None, None, 0);
    // SAFETY: the handle is open while the callbacks run.
    let module = unsafe { (dw.dwfl_addrmodule)(c.dwfl(), pc_adjusted) };
    if !module.is_null() {
        // SAFETY: the module belongs to that handle.
        symbol = unsafe { symbol_name(dw, module, pc_adjusted) };
        let mut start = 0;
        // SAFETY: as above, and what is NULL is not returned.
        let name = unsafe {
            (dw.dwfl_module_info)(
                module,
                null_mut(),
                &raw mut start,
                null_mut(),
                null_mut(),
                null_mut(),
                null_mut(),
                null_mut(),
            )
        };
        // SAFETY: NULL or a string that belongs to the module.
        fname = unsafe { string(name) };
        module_offset = pc.wrapping_sub(start);
    }

    let n_frame = c.n_frame;
    c.print(format_args!(
        "#{n_frame:<2} 0x{pc:016x} {} ({} + 0x{module_offset:x})\n",
        symbol.as_deref().unwrap_or("n/a"),
        fname.as_deref().unwrap_or("n/a")
    ));
    c.n_frame += 1;
    DWARF_CB_OK
}

unsafe extern "C" fn thread_callback(thread: *mut DwflThread, userdata: *mut c_void) -> c_int {
    // SAFETY: parse_core() passes the context, and nobody else uses it meanwhile.
    let c = unsafe { &mut *userdata.cast::<StackContext>() };
    if c.n_thread >= THREADS_MAX {
        return DWARF_CB_ABORT;
    }
    if c.n_thread != 0 {
        c.print(format_args!("\n"));
    }
    c.n_frame = 0;
    // SAFETY: the thread is valid during the callback.
    let tid = unsafe { (c.dw.dwfl_thread_tid)(thread) };
    c.print(format_args!("Stack trace of thread {tid}:\n"));

    let getframes = c.dw.dwfl_thread_getframes;
    // SAFETY: as above.
    if unsafe { getframes(thread, frame_callback, userdata) } < 0 {
        return DWARF_CB_ABORT;
    }
    // SAFETY: the reference from before the call must not be used after it.
    unsafe { (*userdata.cast::<StackContext>()).n_thread += 1 };
    DWARF_CB_OK
}

fn report_module_metadata(c: &mut StackContext, name: &str, metadata: Option<&Value>) {
    let Some(m) = &mut c.m else { return };
    let _ = write!(m, "Module {name}");
    if let Some(metadata) = metadata {
        let field = |key: &str| metadata.get(key).and_then(Value::as_str);
        let (build_id, package, version) = (field("buildId"), field("name"), field("version"));
        if let Some(package) = package {
            let id =
                build_package_reference(field("type"), package, version, field("architecture"));
            let _ = write!(m, " from {id}");
        }
        if let Some(build_id) = build_id
            && !(package.is_some() && version.is_some())
        {
            let _ = write!(m, ", build-id={build_id}");
        }
    }
    m.push('\n');
}

/// The program headers of an object, those that cannot be read left out. `None` without a count.
fn program_headers(libelf: &LibElf, elf: *mut Elf) -> Option<Vec<libc::Elf64_Phdr>> {
    let mut n = 0;
    // SAFETY: the callers pass open objects.
    if unsafe { (libelf.elf_getphdrnum)(elf, &raw mut n) } < 0 {
        return None;
    }
    let mut headers = Vec::new();
    for i in 0..n {
        // SAFETY: the structure is made of integers.
        let mut mem = unsafe { std::mem::zeroed() };
        // SAFETY: as above, the header is copied to where we say.
        if !unsafe { (libelf.gelf_getphdr)(elf, i as c_int, &raw mut mem) }.is_null() {
            headers.push(mem);
        }
    }
    Some(headers)
}

/// The contents of a segment as the library's handle, and where they are in memory. They stay there as
/// long as the object is open.
fn note_segment(
    libelf: &LibElf,
    elf: *mut Elf,
    header: &libc::Elf64_Phdr,
) -> Option<(*mut ElfData, *mut c_void, usize)> {
    // SAFETY: the callers pass open objects, and the library checks the range.
    let data = unsafe {
        (libelf.elf_getdata_rawchunk)(
            elf,
            header.p_offset as i64,
            header.p_filesz as usize,
            ELF_T_NHDR,
        )
    };
    // SAFETY: NULL or a valid descriptor.
    let &ElfData { buf, size, .. } = unsafe { data.as_ref() }?;
    Some((data, buf, size))
}

struct ParsedMetadata {
    done: bool,
    interpreter_found: bool,
}

/// Looks for the notes in the program headers. They are in the binary itself, and the linker puts them
/// next to the build ID so that they are in the first page of a module in a core file as well.
fn parse_metadata(
    c: &mut StackContext,
    name: &str,
    id_json: Option<&Value>,
    elf: *mut Elf,
) -> Result<ParsedMetadata> {
    let mut ret = ParsedMetadata {
        done: false,
        interpreter_found: false,
    };
    let mut package_metadata_found = false;
    if c.modules.contains(name) {
        return Ok(ret);
    }

    // Not an error: this is called for core files, which may be broken.
    let Some(headers) = program_headers(c.libelf, elf) else {
        return Ok(ret);
    };
    for header in headers {
        if header.p_type == libc::PT_INTERP {
            ret.interpreter_found = true;
            continue;
        }
        if header.p_type != libc::PT_NOTE {
            continue;
        }
        let Some((data, buf, size)) = note_segment(c.libelf, elf, &header) else {
            continue;
        };
        let bytes = if buf.is_null() {
            &[]
        } else {
            // SAFETY: the library says how much there is, and the object is open for all of this function.
            unsafe { std::slice::from_raw_parts(buf.cast::<u8>(), size) }
        };

        let mut note_offset = 0;
        while note_offset < bytes.len() {
            let (mut note_header, mut name_offset, mut desc_offset) = (Nhdr::default(), 0, 0);
            // SAFETY: the data is valid.
            note_offset = unsafe {
                (c.libelf.gelf_getnote)(
                    data,
                    note_offset,
                    &raw mut note_header,
                    &raw mut name_offset,
                    &raw mut desc_offset,
                )
            };
            if note_offset == 0 {
                break;
            }
            if note_header.namesz == 0 || note_header.descsz == 0 {
                continue;
            }
            if !matches!(
                note_header.kind,
                ELF_PACKAGE_METADATA_ID | ELF_NOTE_DLOPEN_TYPE
            ) {
                continue;
            }

            // Padding may follow, and the terminating NUL is optional.
            let payload = bytes.get(desc_offset..note_offset).unwrap_or_default();
            let payload = &payload[..payload
                .iter()
                .position(|b| *b == 0)
                .unwrap_or(payload.len())];
            let mut v = parse_json(payload).map_err(|e| {
                log_error_errno!(e, "json_parse on \"{}\" failed", cescape(payload))
            })?;

            if note_header.kind == ELF_PACKAGE_METADATA_ID {
                // The build ID was found first, and it would be lost otherwise.
                if let Some(id_json) = id_json {
                    merge_object(&mut v, id_json).map_err(|e| {
                        log_error_errno!(
                            e,
                            "sd_json_variant_merge of package meta with buildId failed"
                        )
                    })?;
                }
                report_module_metadata(c, name, Some(&v));
                merge_object(&mut c.package_metadata, &json!({ name: v })).map_err(|e| {
                    log_error_errno!(
                        e,
                        "sd_json_variant_merge of package meta with buildId failed"
                    )
                })?;
                package_metadata_found = true;
            } else if let Some(dlopen_metadata) = &mut c.dlopen_metadata
                && let Kind::Array(v) = v.into_kind()
            {
                dlopen_metadata.extend(v);
            }

            c.modules.insert(name.to_owned());
            if c.dlopen_metadata.is_none() {
                ret.done = true;
                return Ok(ret);
            }
        }
    }
    ret.done = c.dlopen_metadata.is_none() && package_metadata_found;
    Ok(ret)
}

/// The build ID, of the module in a core file or else of the object.
fn parse_buildid(
    c: &mut StackContext,
    module: Option<*mut DwflModule>,
    elf: *mut Elf,
    name: &str,
) -> Option<Value> {
    let mut id = null::<u8>();
    let id_len = match module {
        Some(module) => {
            let mut id_vaddr = 0;
            // SAFETY: the module is that of a callback, valid as long as it runs.
            let n = unsafe { (c.dw.dwfl_module_build_id)(module, &raw mut id, &raw mut id_vaddr) };
            n as isize
        }
        // SAFETY: without a module the object is an open one.
        None => unsafe { (c.dw.dwelf_elf_gnu_build_id)(elf, (&raw mut id).cast()) },
    };
    if id_len <= 0 {
        c.print(format_args!("Module {name} without build-id.\n"));
        return None;
    }
    // SAFETY: the library returned the length.
    let id = unsafe { std::slice::from_raw_parts(id, id_len as usize) };
    Some(Builder::new().hex("buildId", id).build())
}

unsafe extern "C" fn module_callback(
    module: *mut DwflModule,
    _userdata: *mut *mut c_void,
    name: *const c_char,
    start: u64,
    arg: *mut c_void,
) -> c_int {
    // SAFETY: parse_core() passes the context, and nobody else uses it meanwhile.
    let c = unsafe { &mut *arg.cast::<StackContext>() };
    // SAFETY: the name is a string if there is one.
    let name = unsafe { string(name) }.unwrap_or_else(|| "(unnamed)".to_owned());

    let id_json = parse_buildid(c, Some(module), null_mut(), &name);

    // This only has the ELF headers for some modules, for others the core file is all there is.
    let mut bias = 0;
    // SAFETY: the module is valid during the callback.
    let mut elf = unsafe { (c.dw.dwfl_module_getelf)(module, &raw mut bias) };
    if elf.is_null() {
        elf = c.elf();
    } else {
        match parse_metadata(c, &name, id_json.as_ref(), elf) {
            Err(_) => return DWARF_CB_ABORT,
            Ok(ParsedMetadata { done: true, .. }) => return DWARF_CB_OK,
            Ok(_) => {}
        }
    }

    // The metadata is in the first page of the module, which is in the core file.
    let Some(headers) = program_headers(c.libelf, elf) else {
        log_warning!(
            "Could not parse number of program headers from core file: {}",
            c.elf_errmsg(Some(-1))
        );
        report_module_metadata(c, &name, id_json.as_ref());
        return DWARF_CB_OK;
    };
    for header in headers {
        if header.p_type != libc::PT_LOAD {
            continue;
        }
        let Some(end_of_segment) = header.p_vaddr.checked_add(header.p_memsz) else {
            log_error!(
                "Abort due to corrupted core dump, end of segment address {:#x} + {:#x} overflows",
                header.p_vaddr,
                header.p_memsz
            );
            return DWARF_CB_ABORT;
        };
        if start < header.p_vaddr || start >= end_of_segment {
            continue;
        }
        let Some((_, buf, size)) = note_segment(c.libelf, elf, &header) else {
            continue;
        };
        // SAFETY: the memory belongs to the object, which stays open longer than the new one.
        let memelf = unsafe { (c.libelf.elf_memory)(buf.cast(), size) };
        if memelf.is_null() {
            continue;
        }
        let memelf = ElfHandle(c.libelf, memelf);
        match parse_metadata(c, &name, id_json.as_ref(), memelf.1) {
            Err(_) => return DWARF_CB_ABORT,
            Ok(ParsedMetadata { done: true, .. }) => break,
            Ok(_) => {}
        }
    }
    DWARF_CB_OK
}

fn elf_begin(c: &mut StackContext, fd: BorrowedFd<'_>, what: &str) -> Result {
    // SAFETY: only announces the version we know, which the library insists on.
    unsafe { (c.libelf.elf_version)(EV_CURRENT) };
    // SAFETY: the descriptor stays open as long as the object is in use.
    let elf = unsafe { (c.libelf.elf_begin)(fd.as_raw_fd(), ELF_C_READ_MMAP, null_mut()) };
    if elf.is_null() {
        log_warning!(
            "Could not parse {what} file, elf_begin() failed: {}",
            c.elf_errmsg(None)
        );
        return Err(Errno::EINVAL);
    }
    c.elf = Some(ElfHandle(c.libelf, elf));
    Ok(())
}

/// What is parsed is in the context that is returned.
fn parse_core(
    fd: BorrowedFd<'_>,
    executable: Option<&str>,
    root: Option<&str>,
    want: ElfObjectWants,
) -> Result<StackContext> {
    let mut c = StackContext::new(want)?;
    lseek(fd, 0, Whence::SeekSet)
        .map_err(|e| log_warning_errno!(e, "Failed to seek to beginning of the core file"))?;
    elf_begin(&mut c, fd, "core")?;

    let dw = c.dw;
    let callbacks = DwflCallbacks {
        find_elf: dw.dwfl_build_id_find_elf,
        section_address: dw.dwfl_offline_section_address,
        find_debuginfo: dw.dwfl_standard_find_debuginfo,
        debuginfo_path: null_mut(),
    };
    let failed = |c: &StackContext, what: &str| {
        log_full_synthetic!(
            sd_basic::log::LOG_WARNING,
            Errno::EINVAL,
            "Could not parse core file, {what}() failed: {}",
            c.dwfl_errmsg()
        )
    };

    // SAFETY: the callbacks outlive the handle, which is closed below.
    let dwfl = unsafe { (dw.dwfl_begin)(&raw const callbacks) };
    if dwfl.is_null() {
        return Err(failed(&c, "dwfl_begin"));
    }
    c.dwfl = Some(DwflHandle(dw, dwfl));

    if let Some(root) = root.filter(|root| !empty_or_root(Some(root))) {
        let root = CString::new(root).unwrap();
        // SAFETY: the library copies the string.
        assert_eq!(0, unsafe { (dw.dwfl_set_sysroot)(dwfl, root.as_ptr()) });
    }

    let Ok(executable) = executable.map(CString::new).transpose() else {
        return Err(Errno::EINVAL);
    };
    let executable = executable.as_ref().map_or(null(), |e| e.as_ptr());
    let elf = c.elf();
    // SAFETY: both handles are open, and the path is NULL or a string.
    if unsafe { (dw.dwfl_core_file_report)(dwfl, elf, executable) } < 0 {
        return Err(failed(&c, "dwfl_core_file_report"));
    }
    // SAFETY: there is no callback to run.
    if unsafe { (dw.dwfl_report_end)(dwfl, null_mut(), null_mut()) } != 0 {
        return Err(failed(&c, "dwfl_report_end"));
    }
    let userdata = (&raw mut c).cast();
    // SAFETY: the callback gets at the context through this pointer only, and it is not used otherwise
    // while that runs.
    if unsafe { (dw.dwfl_getmodules)(dwfl, module_callback, userdata, 0) } < 0 {
        return Err(failed(&c, "dwfl_getmodules"));
    }
    // SAFETY: both handles are open.
    if unsafe { (dw.dwfl_core_file_attach)(dwfl, elf) } < 0 {
        return Err(failed(&c, "dwfl_core_file_attach"));
    }
    // SAFETY: as for dwfl_getmodules().
    if unsafe { (dw.dwfl_getthreads)(dwfl, thread_callback, userdata) } < 0 {
        return Err(failed(&c, "dwfl_getthreads"));
    }
    c.dwfl = None;
    Ok(c)
}

pub fn parse_elf(
    fd: BorrowedFd<'_>,
    executable: Option<&str>,
    root: Option<&str>,
    want: ElfObjectWants,
) -> Result<ElfObject> {
    let mut c = StackContext::new(want)?;
    lseek(fd, 0, Whence::SeekSet)
        .map_err(|e| log_warning_errno!(e, "Failed to seek to beginning of the ELF file"))?;
    elf_begin(&mut c, fd, "ELF")?;

    // SAFETY: the structure is made of integers.
    let mut elf_header: libc::Elf64_Ehdr = unsafe { std::mem::zeroed() };
    // SAFETY: the object is open.
    if unsafe { (c.libelf.gelf_getehdr)(c.elf(), &raw mut elf_header) }.is_null() {
        log_warning!(
            "Could not parse ELF file, gelf_getehdr() failed: {}",
            c.elf_errmsg(None)
        );
        return Err(Errno::EINVAL);
    }

    let elf_type = if elf_header.e_type == ET_CORE {
        // Metadata about dlopen() is collected always here, which decides how many notes are looked at.
        let core = parse_core(fd, executable, root, want | ElfObjectWants::DLOPEN_METADATA)
            .map_err(|e| log_warning_errno!(e, "Failed to inspect core file"))?;
        if let (Some(m), Some(out)) = (&mut c.m, &core.m) {
            *m += out;
        }
        c.package_metadata = core.package_metadata.clone();
        c.dlopen_metadata = c.dlopen_metadata.and(core.dlopen_metadata.clone());
        "coredump"
    } else {
        let e = executable.unwrap_or("(unnamed)");
        let elf = c.elf();
        let id_json = parse_buildid(&mut c, None, elf, e);
        let parsed = parse_metadata(&mut c, e, id_json.as_ref(), elf)
            .map_err(|e| log_warning_errno!(e, "Failed to parse package metadata of ELF file"))?;
        // Without package metadata the build ID is still worth returning.
        if c.package_metadata.is_null()
            && let Some(id_json) = id_json
        {
            c.package_metadata = json!({ e: id_json });
        }
        if parsed.interpreter_found {
            "executable"
        } else {
            "library"
        }
    };

    let mut elf_metadata = json!({ "elfType": elf_type });
    // SAFETY: any number will do.
    let machine = unsafe { (c.dw.dwelf_elf_e_machine_string)(elf_header.e_machine.into()) };
    // SAFETY: the library returns NULL or a string of its own.
    if let Some(elf_architecture) = unsafe { string(machine) } {
        merge_object(
            &mut elf_metadata,
            &json!({ "elfArchitecture": elf_architecture }),
        )
        .map_err(|e| log_warning_errno!(e, "Failed to add elfArchitecture field"))?;
        c.print(format_args!(
            "ELF object binary architecture: {elf_architecture}\n"
        ));
    }
    // Always at the beginning, so that they are easy to find.
    if !c.package_metadata.is_null() {
        merge_object(&mut elf_metadata, &c.package_metadata)
            .map_err(|e| log_warning_errno!(e, "Failed to merge JSON objects"))?;
    }

    Ok(ElfObject {
        text: c.m.take(),
        package_metadata: want
            .contains(ElfObjectWants::PACKAGE_METADATA)
            .then_some(elf_metadata),
        dlopen_metadata: c
            .dlopen_metadata
            .take()
            .filter(|v| !v.is_empty())
            .map(Value::from),
    })
}

/// What the function makes of a file, in a process of its own: elfutils crashes with some damaged files.
fn in_child(f: impl FnOnce() -> Result<ElfObject>) -> String {
    let mut fds = [0; 2];
    // SAFETY: there is a place for two descriptors.
    assert_eq!(0, unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) });
    // SAFETY: they are ours.
    let [mut read, write] = fds.map(|fd| unsafe { File::from_raw_fd(fd) });
    // SAFETY: the child only runs the function. Other threads may hold a lock, which the test harness avoids with one thread.
    let pid = unsafe { libc::fork() };
    if pid == 0 {
        // Nobody wants a core dump of this.
        // SAFETY: only flags.
        unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0) };
        // SAFETY: as above.
        unsafe { libc::alarm(60) };
        let memory = libc::rlimit {
            rlim_cur: 6_000_000_000,
            rlim_max: 6_000_000_000,
        };
        // SAFETY: as above.
        unsafe { libc::setrlimit(libc::RLIMIT_AS, &raw const memory) };
        let text = match f() {
            Ok(o) => format!(
                "{}\n{:?}\n{:?}",
                o.text.unwrap_or_default(),
                o.package_metadata,
                o.dlopen_metadata
            ),
            Err(e) => format!("{e}"),
        };
        let _ = std::io::Write::write_all(&mut &write, text.as_bytes());
        // SAFETY: nothing of the parent is flushed or freed here.
        unsafe { libc::_exit(0) };
    }
    drop(write);
    let mut text = String::new();
    std::io::Read::read_to_string(&mut read, &mut text).unwrap();
    let mut status = 0;
    // SAFETY: our child, and a place for its status.
    unsafe { libc::waitpid(pid, &raw mut status, 0) };
    if status == 0 {
        text
    } else {
        format!("status {status}")
    }
}

/// A module without a file and without an ID is named twice by C.
fn without_repetition(text: &str) -> String {
    let mut lines: Vec<&str> = Vec::new();
    for line in text.lines() {
        let is_repeated = lines
            .last()
            .and_then(|last| last.strip_suffix(" without build-id."))
            .is_some_and(|name| name == line);
        if !is_repeated {
            lines.push(line);
        }
    }
    lines.join("\n")
}

fn both(core: &Path, executable: Option<&str>) -> [String; 2] {
    let file = File::open(core).unwrap();
    let want = ElfObjectWants::all();
    [
        in_child(|| super::parse_elf(file.as_fd(), executable, None, want)),
        without_repetition(&in_child(|| {
            parse_elf(file.as_fd(), executable, None, want)
        })),
    ]
}

fn core_dumps() -> Vec<(PathBuf, Option<String>)> {
    let directory = std::env::var("CORE_DUMPS").expect("$CORE_DUMPS is not set");
    let mut found: Vec<_> = std::fs::read_dir(directory)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|e| e == "core"))
        .map(|path| {
            let executable = std::fs::read_link(path.with_extension("exe"));
            (
                path,
                executable.ok().map(|p| p.to_str().unwrap().to_owned()),
            )
        })
        .collect();
    found.sort();
    assert!(!found.is_empty());
    found
}

/// With overlayfs, the kernel's list of files has paths that nobody finds.
fn with_other_paths(core: &Path) -> Vec<u8> {
    const FILES: u32 = 0x4649_4c45;
    const FROM: &[u8] = b"/programs/";
    let mut data = std::fs::read(core).unwrap();
    let start = data.as_ptr() as usize;
    let mut found = Vec::new();
    for note in sd_elf::elf::Elf::parse(&data).unwrap().notes() {
        if note.kind == FILES {
            let mut parts = note.desc.windows(FROM.len());
            while let Some(part) = parts.find(|part| *part == FROM) {
                found.push(part.as_ptr() as usize - start);
            }
        }
    }
    assert!(!found.is_empty(), "{core:?}");
    for at in found {
        data[at..at + FROM.len()].copy_from_slice(b"/elsewher/");
    }
    data
}

#[test]
#[ignore = "needs $ELFUTILS and $CORE_DUMPS"]
fn core_dumps_like_elfutils() {
    LibDw::get();
    LibElf::get();
    let copy = std::env::temp_dir().join(format!("paths-{}.core", std::process::id()));
    let (mut n, mut different) = (0, 0);
    for (core, executable) in core_dumps() {
        // C does not know where such a file is, unless it is told, and does not find the one next to it.
        let is_separate = core.to_str().unwrap().contains("-link@");
        std::fs::write(&copy, with_other_paths(&core)).unwrap();
        for (file, executable) in [
            (&core, executable.as_deref()),
            (&core, None),
            (&copy, executable.as_deref()),
        ] {
            if is_separate && (executable.is_none() || file == &copy) {
                continue;
            }
            n += 1;
            let [ours, theirs] = both(file, executable);
            if ours != theirs {
                different += 1;
                println!(
                    "{core:?} {file:?} {executable:?}\n--- ours\n{ours}\n--- elfutils\n{theirs}"
                );
            }
        }
    }
    std::fs::remove_file(&copy).unwrap();
    println!("{n} compared, {different} differ");
    assert_eq!(different, 0);
}

/// The machine of a core file with the size of its words, `None` if it is something else.
fn machine_of_core(path: &Path) -> Option<(u8, u16)> {
    let data = std::fs::read(path).unwrap();
    let header = data.get(..20).filter(|h| h.starts_with(b"\x7fELF"))?;
    let number = |i: usize| match header[5] {
        2 => u16::from_be_bytes([header[i], header[i + 1]]),
        _ => u16::from_le_bytes([header[i], header[i + 1]]),
    };
    (number(16) == ET_CORE).then(|| (header[4], number(18)))
}

/// Intel386, x86-64 and AArch64, those that sd-elf knows. The kernel only writes others if it runs on such a machine.
const MACHINES: [(u8, u16); 3] = [(1, 3), (2, 62), (2, 183)];

/// Where ours says something else about a file of elfutils' tests, and why.
const DIFFERENT: &[(&str, bool, &str)] = &[
    (
        "testfile62",
        false,
        "the memory of a kernel, which elfutils refuses",
    ),
    (
        "testfile70.core",
        true,
        "without a list of files elfutils does not use the program that it is told, and ours does",
    ),
    (
        "testfile70.core",
        false,
        "elfutils leaves out a frame with the address 0",
    ),
];

/// The files that elfutils' own tests read. `$ELFUTILS_TESTS` is what `unit-tests/small-libraries.nix` makes of them.
#[test]
#[ignore = "needs $ELFUTILS and $ELFUTILS_TESTS"]
fn files_of_elfutils() {
    LibDw::get();
    LibElf::get();
    let directory = std::env::var("ELFUTILS_TESTS").expect("$ELFUTILS_TESTS is not set");
    let directory = Path::new(&directory);
    let entries = std::fs::read_dir(directory).unwrap().map(|e| e.unwrap());
    let mut files: Vec<_> = entries
        .filter(|e| e.metadata().unwrap().is_file())
        .map(|e| e.file_name().into_string().unwrap())
        .collect();
    files.sort();
    let mut counts = std::collections::BTreeMap::<_, usize>::new();
    let mut wrong = Vec::new();
    for name in &files {
        let path = directory.join(name);
        // The program that a core file is of, if it is there.
        let program = [".core", "_core", "-core"].iter().find_map(|end| {
            let name = name.strip_suffix(end)?;
            let names = [".exec", ""].iter().map(|end| format!("{name}{end}"));
            let found = names.into_iter().find(|n| files.contains(n))?;
            Some(directory.join(found).to_str().unwrap().to_owned())
        });
        let itself = path.to_str().unwrap();
        let machine = machine_of_core(&path);
        for with_program in [true, false] {
            if with_program && program.is_none() && machine.is_some() {
                continue;
            }
            let executable = with_program.then(|| program.as_deref().unwrap_or(itself));
            let [ours, theirs] = both(&path, executable);
            let expected = DIFFERENT
                .iter()
                .any(|d| (d.0, d.1) == (name.as_str(), with_program));
            let is_right = (ours == theirs) != expected;
            let (kind, is_right) = if machine.is_some_and(|m| !MACHINES.contains(&m)) {
                ("core file of another processor", ours.starts_with("EINVAL"))
            } else if expected {
                ("known difference", is_right)
            } else if theirs.contains("\"coredump\"") {
                ("core file", is_right)
            } else if theirs.contains('\n') {
                ("other file", is_right)
            } else {
                ("refused", is_right)
            };
            *counts.entry(kind).or_default() += 1;
            if !is_right {
                wrong.push(format!(
                    "{name} {executable:?} ({kind})\n--- ours\n{ours}\n--- elfutils\n{theirs}"
                ));
            }
        }
    }
    println!("{} files, {counts:?}, {} wrong", files.len(), wrong.len());
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// Nobody has to agree on what a damaged file says. But we neither crash nor take long.
#[test]
#[ignore = "needs $ELFUTILS and $CORE_DUMPS"]
fn damaged_core_dumps() {
    LibDw::get();
    LibElf::get();
    let dumps = core_dumps();
    let mut state = 0x9e37_79b9_7f4a_7c15u64;
    let mut random = |n: usize| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        (state >> 11) as usize % n
    };
    let copy = std::env::temp_dir().join(format!("damaged-{}.core", std::process::id()));
    let (mut same, mut different) = (0, 0);
    let n = std::env::var("N").map_or(500, |n| n.parse().unwrap());
    for _ in 0..n {
        let (core, executable) = &dumps[random(dumps.len())];
        let mut data = std::fs::read(core).unwrap();
        if data.len() > 4 << 20 {
            continue;
        }
        for _ in 0..=random(8) {
            // The headers and most of the notes are at the start.
            let near = if random(3) == 0 {
                data.len()
            } else {
                data.len().min(8192)
            };
            let at = random(near);
            data[at] = [0, 1, 0x7f, 0x80, 0xff, random(256) as u8][random(6)];
        }
        if random(10) == 0 {
            data.truncate(random(data.len()));
        }
        std::fs::write(&copy, data).unwrap();
        let [ours, theirs] = both(&copy, executable.as_deref());
        assert!(!ours.starts_with("status"), "{core:?}: {ours}");
        *if ours == theirs {
            &mut same
        } else {
            &mut different
        } += 1;
    }
    std::fs::remove_file(&copy).unwrap();
    println!("{same} like elfutils, {different} not");
}
