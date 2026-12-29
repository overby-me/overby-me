//! `src/shared/elf-util.c`: stack traces, package and dlopen metadata of core files and other ELF objects. `sd-elf` has the
//! part of elfutils.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};

use nix::fcntl::{FcntlArg, OFlag, fcntl};
use nix::unistd::pipe2;
use sd_basic::coredump_util::{SuidDumpMode, set_dumpable};
use sd_basic::escape::cescape;
use sd_basic::fileio::{ReadFullFileFlags, read_full_fd};
use sd_basic::io_util::loop_write;
use sd_basic::json::{Value, json};
use sd_basic::path_util::empty_or_root;
use sd_basic::process_util::{ForkFlags, ForkResult, pidref_safe_fork_full, report_errno_and_exit};
use sd_basic::{
    Errno, Result, log_error, log_error_errno, log_warning, log_warning_errno,
    log_warning_errno_field,
};
use sd_elf::Program;
use sd_elf::elf::{ET_CORE, Elf, PT_INTERP, PT_LOAD, PT_NOTE, machine_name, notes};
use sd_elf::file::{Mapping, Places};
use sd_varlink::json::{self, Builder, Kind, ParseFlags, merge_object};

const FRAMES_MAX: usize = 64;
const THREADS_MAX: usize = 64;

/// The type of notes with package metadata, see
/// <https://systemd.io/ELF_PACKAGE_METADATA/>.
const ELF_PACKAGE_METADATA_ID: u32 = 0xcafe1a7e;
/// The type of notes with dlopen metadata, `SD_ELF_NOTE_DLOPEN_TYPE`.
const ELF_NOTE_DLOPEN_TYPE: u32 = 0x407c0c0a;

/// This much is written to each of the pipes at most.
const COREDUMP_PIPE_MAX: usize = 1024 * 1024;

struct StackContext {
    /// What is written for people to read, if anybody wants it.
    m: Option<String>,
    package_metadata: Value,
    dlopen_metadata: Option<Vec<Value>>,
    modules: BTreeSet<String>,
}

impl StackContext {
    fn new(want: ElfObjectWants) -> Self {
        Self {
            m: want.contains(ElfObjectWants::TEXT).then(String::new),
            package_metadata: Value::NULL,
            dlopen_metadata: want
                .contains(ElfObjectWants::DLOPEN_METADATA)
                .then(Vec::new),
            modules: BTreeSet::new(),
        }
    }

    fn print(&mut self, args: std::fmt::Arguments<'_>) {
        if let Some(m) = &mut self.m {
            let _ = m.write_fmt(args);
        }
    }
}

fn print_threads(c: &mut StackContext, program: &Program<'_>) {
    for (i, thread) in program.core.threads().take(THREADS_MAX).enumerate() {
        if i != 0 {
            c.print(format_args!("\n"));
        }
        c.print(format_args!("Stack trace of thread {}:\n", thread.tid));
        let mut frames = program.frames(&thread);
        for (i, frame) in frames.by_ref().take(FRAMES_MAX).enumerate() {
            // The return address may be in the next function already, if the call was the last instruction.
            let module = program.module(frame.call());
            let symbol = module.and_then(|module| program.function(module, frame.call()));
            let (name, start) =
                module.map_or(("n/a", frame.pc()), |module| (&module.name, module.start));
            c.print(format_args!(
                "#{i:<2} 0x{:016x} {} ({name} + 0x{:x})\n",
                frame.pc(),
                symbol.as_deref().unwrap_or("n/a"),
                frame.pc().wrapping_sub(start)
            ));
        }
        // As in C: a thread whose stack has no proper end is the last one.
        if frames.has_failed {
            break;
        }
    }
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
    elf: &Elf<'_>,
) -> Result<ParsedMetadata> {
    let mut ret = ParsedMetadata {
        done: false,
        interpreter_found: false,
    };
    let mut package_metadata_found = false;
    if c.modules.contains(name) {
        return Ok(ret);
    }

    for header in elf.segments() {
        if header.kind == PT_INTERP {
            ret.interpreter_found = true;
            continue;
        }
        if header.kind != PT_NOTE {
            continue;
        }
        let Some(bytes) = elf.bytes(header.offset, header.file_size) else {
            continue;
        };
        for note in notes(elf.endian, bytes) {
            if note.name_size == 0 || note.desc.is_empty() {
                continue;
            }
            if !matches!(note.kind, ELF_PACKAGE_METADATA_ID | ELF_NOTE_DLOPEN_TYPE) {
                continue;
            }

            // The terminating NUL is optional.
            let payload = note.desc.split(|b| *b == 0).next().unwrap_or_default();
            let mut v = parse_json(payload).map_err(|e| {
                log_error_errno!(e, "json_parse on \"{}\" failed", cescape(payload))
            })?;

            if note.kind == ELF_PACKAGE_METADATA_ID {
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
fn parse_buildid(c: &mut StackContext, id: Option<&[u8]>, name: &str) -> Option<Value> {
    let Some(id) = id else {
        c.print(format_args!("Module {name} without build-id.\n"));
        return None;
    };
    Some(Builder::new().hex("buildId", id).build())
}

fn parse_module(
    c: &mut StackContext,
    program: &Program<'_>,
    module: &sd_elf::module::Module<'_>,
) -> Result {
    let name = &module.name;
    let id_json = parse_buildid(c, program.build_id(module), name);

    // There is no file for some modules, for them the core file is all there is.
    let elf = program.elf(module);
    if let Some(elf) = &elf
        && parse_metadata(c, name, id_json.as_ref(), elf)?.done
    {
        return Ok(());
    }

    // The metadata is in the first page of the module, which is in the core file.
    for header in elf.unwrap_or(program.core.elf).segments() {
        if header.kind != PT_LOAD {
            continue;
        }
        let Some(end_of_segment) = header.address.checked_add(header.memory_size) else {
            log_error!(
                "Abort due to corrupted core dump, end of segment address {:#x} + {:#x} overflows",
                header.address,
                header.memory_size
            );
            return Err(Errno::EINVAL);
        };
        if module.start < header.address || module.start >= end_of_segment {
            continue;
        }
        let Some(memelf) = elf
            .unwrap_or(program.core.elf)
            .bytes(header.offset, header.file_size)
            .and_then(Elf::parse)
        else {
            continue;
        };
        if parse_metadata(c, name, id_json.as_ref(), &memelf)?.done {
            break;
        }
    }
    Ok(())
}

/// What is parsed is in the context that is returned.
fn parse_core(
    elf: Elf<'_>,
    executable: Option<&str>,
    root: Option<&str>,
    want: ElfObjectWants,
) -> Result<StackContext> {
    let mut c = StackContext::new(want);
    let places = Places {
        root: root
            .filter(|root| !empty_or_root(Some(root)))
            .map(Into::into),
        debug: None,
        // As in elfutils.
        may_leave_root: executable.is_some(),
    };
    let program = Program::new(elf, executable, places);
    if !program.core.is_supported() {
        return Err(log_warning_errno_field!(
            Errno::EINVAL,
            "Could not parse core file, its architecture is not supported."
        ));
    }
    if program.core.threads().next().is_none() {
        return Err(log_warning_errno_field!(
            Errno::EINVAL,
            "Could not parse core file, there are no threads in it."
        ));
    }
    for module in &program.modules {
        if parse_module(&mut c, &program, module).is_err() {
            break;
        }
    }
    print_threads(&mut c, &program);
    Ok(c)
}

fn parse_elf(
    fd: BorrowedFd<'_>,
    executable: Option<&str>,
    root: Option<&str>,
    want: ElfObjectWants,
) -> Result<ElfObject> {
    let mut c = StackContext::new(want);
    let mapping =
        Mapping::new(fd).map_err(|e| log_warning_errno!(e, "Failed to map the ELF file"))?;
    let Some(elf) = Elf::parse(mapping.bytes()) else {
        return Err(log_warning_errno_field!(
            Errno::EINVAL,
            "Could not parse ELF file, it has no valid header."
        ));
    };

    let elf_type = if elf.kind == ET_CORE {
        // Metadata about dlopen() is collected always here, which decides how many notes are looked at.
        let core = parse_core(
            elf,
            executable,
            root,
            want | ElfObjectWants::DLOPEN_METADATA,
        )
        .map_err(|e| log_warning_errno!(e, "Failed to inspect core file"))?;
        if let (Some(m), Some(out)) = (&mut c.m, &core.m) {
            *m += out;
        }
        c.package_metadata = core.package_metadata.clone();
        c.dlopen_metadata = c.dlopen_metadata.and(core.dlopen_metadata.clone());
        "coredump"
    } else {
        let e = executable.unwrap_or("(unnamed)");
        let id_json = parse_buildid(&mut c, elf.build_id(), e);
        let parsed = parse_metadata(&mut c, e, id_json.as_ref(), &elf)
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
    if let Some(elf_architecture) = machine_name(elf.machine) {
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

/// Parses a core file or another ELF object in a child without privileges, as it is untrusted input. `fork_disable_dump` is for a crash
/// of ourselves: the child would dump core again and again.
pub fn parse_elf_object(
    fd: BorrowedFd<'_>,
    executable: Option<&str>,
    root: Option<&str>,
    fork_disable_dump: bool,
    want: ElfObjectWants,
) -> Result<ElfObject> {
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

#[cfg(test)]
#[path = "tests/elfutils.rs"]
mod elfutils_tests;
