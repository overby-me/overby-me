//! `src/shared/elf-util.c`: stack traces, package and dlopen metadata of core files and other ELF
//! objects, with elfutils loaded at run time.

use std::collections::BTreeSet;
use std::ffi::{CStr, CString, c_char, c_int, c_long, c_uint, c_void};
use std::fmt::Write as _;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::ptr::{null, null_mut};
use std::sync::OnceLock;

use nix::fcntl::{FcntlArg, OFlag, fcntl};
use nix::unistd::{Whence, lseek, pipe2};
use sd_basic::coredump_util::{SuidDumpMode, set_dumpable};
use sd_basic::dlfcn_util::Library;
use sd_basic::escape::cescape;
use sd_basic::fileio::{ReadFullFileFlags, read_full_fd};
use sd_basic::io_util::loop_write;
use sd_basic::json::{Value, json};
use sd_basic::log::LOG_DEBUG;
use sd_basic::path_util::empty_or_root;
use sd_basic::process_util::{ForkFlags, ForkResult, pidref_safe_fork_full, report_errno_and_exit};
use sd_basic::{Errno, Result, log_error, log_error_errno, log_warning, log_warning_errno};
use sd_varlink::json::{self, Builder, Kind, ParseFlags, merge_object};

use crate::log_full_synthetic;

const FRAMES_MAX: u32 = 64;
const THREADS_MAX: u32 = 64;

/// The type of notes with package metadata, see
/// <https://systemd.io/ELF_PACKAGE_METADATA/>.
const ELF_PACKAGE_METADATA_ID: u32 = 0xcafe1a7e;
/// The type of notes with dlopen metadata, `SD_ELF_NOTE_DLOPEN_TYPE`.
const ELF_NOTE_DLOPEN_TYPE: u32 = 0x407c0c0a;

/// This much is written to each of the pipes at most.
const COREDUMP_PIPE_MAX: usize = 1024 * 1024;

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

sd_basic::dlsym_table! {
    pub struct LibDw("libdw.so.1") {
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

sd_basic::dlsym_table! {
    pub struct LibElf("libelf.so.1") {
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

type SetSysroot = unsafe extern "C" fn(*mut Dwfl, *const c_char) -> c_int;

pub fn dlopen_dw(log_level: i32) -> Result<&'static LibDw> {
    LibDw::get(log_level)
}

pub fn dlopen_elf(log_level: i32) -> Result<&'static LibElf> {
    LibElf::get(log_level)
}

/// Only in newer versions of elfutils, so not a part of the table.
fn dwfl_set_sysroot() -> Option<SetSysroot> {
    static CELL: OnceLock<Option<SetSysroot>> = OnceLock::new();
    dlopen_dw(LOG_DEBUG).ok()?;
    *CELL.get_or_init(|| {
        let library = Library::open("libdw.so.1").ok()?;
        let p = library.symbol("dwfl_set_sysroot", LOG_DEBUG).ok()?;
        // SAFETY: the type is that of the declaration in libdwfl.h.
        Some(unsafe { std::mem::transmute::<*mut c_void, SetSysroot>(p) })
    })
}

pub fn dlopen_dw_has_dwfl_set_sysroot() -> bool {
    dwfl_set_sysroot().is_some()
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
            dw: dlopen_dw(LOG_DEBUG)?,
            libelf: dlopen_elf(LOG_DEBUG)?,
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

fn build_package_reference(
    kind: Option<&str>,
    name: &str,
    version: Option<&str>,
    arch: Option<&str>,
) -> String {
    let mut s = format!("{} {name}", kind.unwrap_or("package"));
    if let Some(version) = version {
        s += "-";
        s += version;
    }
    if let Some(arch) = arch {
        s += ".";
        s += arch;
    }
    s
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
        if let Some(set_sysroot) = dwfl_set_sysroot() {
            let root = CString::new(root).ok().ok_or(Errno::EINVAL)?;
            // SAFETY: the library copies the string.
            if unsafe { set_sysroot(dwfl, root.as_ptr()) } < 0 {
                log_warning!(
                    "Could not set root directory, dwfl_set_sysroot() failed: {}",
                    c.dwfl_errmsg()
                );
                return Err(Errno::EINVAL);
            }
        } else {
            log_warning!(
                "Loaded libdw does not support dwfl_set_sysroot(), ignoring provided root directory."
            );
        }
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

fn parse_elf(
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

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct ElfObjectWants: u32 {
        const TEXT = 1 << 0;
        const PACKAGE_METADATA = 1 << 1;
        const DLOPEN_METADATA = 1 << 2;
    }
}

#[derive(Debug, Default)]
pub struct ElfObject {
    pub text: Option<String>,
    pub package_metadata: Option<Value>,
    pub dlopen_metadata: Option<Value>,
}

fn parse_json(text: &[u8]) -> Result<Value> {
    json::parse(text, ParseFlags::empty()).map_err(|e| e.errno)
}

fn write_json(pipe: &OwnedFd, v: &Value) {
    let _ = fcntl(pipe, FcntlArg::F_SETPIPE_SZ(COREDUMP_PIPE_MAX as i32));
    if let Err(e) = loop_write(pipe.as_fd(), format!("{v}")) {
        log_warning_errno!(e, "Failed to write JSON package metadata, ignoring");
    }
}

fn read_all(pipe: &OwnedFd) -> Result<Vec<u8>> {
    read_full_fd(pipe.as_fd(), None, None, ReadFullFileFlags::empty())
}

fn read_json(pipe: &OwnedFd, what: &str) -> Option<Value> {
    match read_all(pipe) {
        Ok(s) if s.is_empty() => None,
        r => r
            .and_then(|s| parse_json(&s))
            .map_err(|e| log_warning_errno!(e, "Failed to read or parse {what} metadata, ignoring"))
            .ok(),
    }
}

/// Parses a core file or another ELF object in a child without privileges, as it is untrusted input for
/// a library written in C. `fork_disable_dump` is for a crash of ourselves: the child would dump core
/// again and again.
pub fn parse_elf_object(
    fd: BorrowedFd<'_>,
    executable: Option<&str>,
    root: Option<&str>,
    fork_disable_dump: bool,
    want: ElfObjectWants,
) -> Result<ElfObject> {
    dlopen_dw(LOG_DEBUG)?;
    dlopen_elf(LOG_DEBUG)?;

    let new_pipe = || pipe2(OFlag::O_CLOEXEC | OFlag::O_NONBLOCK);
    let wanted = |flag| {
        want.contains(flag)
            .then(new_pipe)
            .transpose()
            .map(Option::unzip)
    };
    let (error_read, error_write) = new_pipe()?;
    let (return_read, return_write) = wanted(ElfObjectWants::TEXT)?;
    let (package_read, package_write) = wanted(ElfObjectWants::PACKAGE_METADATA)?;
    let (dlopen_read, dlopen_write) = wanted(ElfObjectWants::DLOPEN_METADATA)?;

    let mut except_fds: Vec<_> = [&return_write, &package_write, &dlopen_write]
        .into_iter()
        .flatten()
        .map(AsRawFd::as_raw_fd)
        .chain([fd.as_raw_fd(), error_write.as_raw_fd()])
        .collect();
    let r = pidref_safe_fork_full(
        "(sd-parse-elf)",
        None,
        &mut except_fds,
        ForkFlags::RESET_SIGNALS
            | ForkFlags::CLOSE_ALL_FDS
            | ForkFlags::NEW_MOUNTNS
            | ForkFlags::MOUNTNS_SLAVE
            | ForkFlags::NEW_USERNS
            | ForkFlags::WAIT
            | ForkFlags::REOPEN_LOG,
    );
    match r {
        Err(Errno::EPROTO) => {
            let mut buf = [0; 4];
            return match nix::unistd::read(&error_read, &mut buf) {
                Err(Errno::EAGAIN) | Ok(0) => Err(Errno::EPROTO),
                Err(e) => Err(e),
                Ok(4) => Err(Errno::from_raw(i32::from_ne_bytes(buf).saturating_abs())),
                Ok(_) => Err(Errno::EIO),
            };
        }
        Err(e) => return Err(e),
        Ok(ForkResult::Child(_)) => {
            let r = (|| {
                if fork_disable_dump {
                    set_dumpable(SuidDumpMode::Disable)?;
                }
                let object = parse_elf(fd, executable, root, want)?;
                if let (Some(buf), Some(pipe)) = (&object.text, return_write) {
                    let mut buf = buf.as_bytes();
                    if buf.len() > COREDUMP_PIPE_MAX {
                        log_warning!(
                            "Generated backtrace is {} bytes (more than the limit of {COREDUMP_PIPE_MAX} \
                             bytes), backtrace will be truncated.",
                            buf.len()
                        );
                        buf = &buf[..COREDUMP_PIPE_MAX];
                    }
                    let _ = fcntl(&pipe, FcntlArg::F_SETPIPE_SZ(buf.len() as i32));
                    match loop_write(pipe.as_fd(), buf) {
                        Err(Errno::EAGAIN) => {
                            log_warning!("Write failed, backtrace will be truncated.")
                        }
                        r => r?,
                    }
                }
                if let (Some(v), Some(pipe)) = (&object.package_metadata, &package_write) {
                    write_json(pipe, v);
                }
                if let (Some(v), Some(pipe)) = (&object.dlopen_metadata, &dlopen_write) {
                    write_json(pipe, v);
                }
                Ok(())
            })();
            report_errno_and_exit(error_write.as_fd(), r)
        }
        Ok(ForkResult::Parent(_)) => {}
    }
    drop((error_write, return_write, package_write, dlopen_write));

    Ok(ElfObject {
        text: return_read
            .as_ref()
            .map(read_all)
            .transpose()?
            .map(|s| String::from_utf8_lossy(&s).into_owned()),
        package_metadata: package_read
            .as_ref()
            .and_then(|pipe| read_json(pipe, "package")),
        dlopen_metadata: dlopen_read
            .as_ref()
            .and_then(|pipe| read_json(pipe, "dlopen")),
    })
}
