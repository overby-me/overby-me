use std::path::PathBuf;
use std::time::{Duration, Instant};

use sd_basic::tmpfile_util::mkdtemp_malloc;

use super::*;
use crate::build::{
    ElfSpec, Format, LARGE, SMALL, SectionSpec, aarch64, core, i386, symbol, x86_64,
};
use crate::elf::{
    EM_386, EM_AARCH64, EM_X86_64, ET_DYN, ET_EXEC, PT_DYNAMIC, PT_INTERP, PT_LOAD, PT_NOTE,
};

const STACK: u64 = 0x7fff_0000;

/// The addresses of a thread's frames, and whether its stack has no proper end.
fn addresses(program: &Program<'_>) -> (Vec<u64>, bool) {
    let thread = program.core.threads().next().unwrap();
    let mut frames = program.frames(&thread);
    let all = frames.by_ref().take(64).map(|frame| frame.pc()).collect();
    (all, frames.has_failed)
}

fn program(file: &[u8]) -> Program<'_> {
    Program::new(Elf::parse(file).unwrap(), None, Places::default())
}

/// A stack without any tables: frame pointers and what is behind them, and then words that nobody uses.
fn trace(
    f: Format,
    machine: u16,
    registers: Vec<u64>,
    notes: &[Vec<u8>],
    stack: &[u64],
) -> (Vec<u64>, bool) {
    let file = core(
        f,
        machine,
        &[(1, registers)],
        notes,
        &[(STACK, f.words(stack))],
    );
    addresses(&program(&file))
}

#[test]
fn frame_pointers() {
    let x86 = |rsp, rbp, stack: &[u64]| trace(LARGE, EM_X86_64, x86_64(1, rsp, rbp), &[], stack);
    assert_eq!(
        x86(STACK, STACK, &[STACK + 32, 2, 0, 0, 0, 3]),
        (vec![1, 2, 3], true)
    );
    // The next one is not further up, or not there.
    assert_eq!(x86(STACK, STACK, &[STACK, 2]), (vec![1, 2], true));
    assert_eq!(x86(STACK + 16, STACK, &[STACK + 32, 2]), (vec![1], true));
    assert_eq!(x86(STACK, 0x1234, &[]), (vec![1], true));

    let i386 = |esp, ebp, stack: &[u64]| trace(SMALL, EM_386, i386(1, esp, ebp), &[], stack);
    assert_eq!(
        i386(STACK, STACK, &[STACK + 8, 2, STACK + 16, 3, 5, 4]),
        (vec![1, 2, 3], true)
    );
    assert_eq!(i386(STACK, STACK, &[0, 2]), (vec![1], true));

    let arm =
        |sp, fp, lr, stack: &[u64]| trace(LARGE, EM_AARCH64, aarch64(1, sp, fp, lr), &[], stack);
    // The address to return to is in a register first.
    assert_eq!(
        arm(STACK, STACK, 2, &[STACK + 16, 3, 0, 4]),
        (vec![1, 2, 3, 4], true)
    );
    assert_eq!(arm(STACK, 0, 2, &[]), (vec![1, 2], true));
    assert_eq!(arm(STACK, 8, 2, &[]), (vec![1], true));
}

/// The kernel says which bits of an address are its signature.
#[test]
fn signed_addresses() {
    let mask = 0xff7f_0000_0000_0000;
    let note = LARGE.note("LINUX", 0x406, &LARGE.words(&[0, mask]));
    let registers = aarch64(1, STACK, STACK, 0x1234_0000_0000_0002);
    let stack = [STACK + 16, 0x5678_0000_0000_0003, 0, 4];
    assert_eq!(
        trace(LARGE, EM_AARCH64, registers, &[note], &stack),
        (vec![1, 2, 3, 4], true)
    );
}

#[test]
fn threads_and_processors() {
    let threads = [(7, x86_64(1, 0, 0)), (9, x86_64(2, 0, 0))];
    let file = core(LARGE, EM_X86_64, &threads, &[], &[]);
    let program = program(&file);
    assert!(program.core.is_supported());
    let found: Vec<_> = program
        .core
        .threads()
        .map(|t| (t.tid, t.registers.pc))
        .collect();
    assert_eq!(found, [(7, 1), (9, 2)]);

    let is_supported = |f, machine| {
        let file = core(f, machine, &[], &[], &[]);
        self::program(&file).core.is_supported()
    };
    assert!(is_supported(SMALL, EM_386) && is_supported(LARGE, EM_AARCH64));
    // x32, and RISC-V
    assert!(!is_supported(SMALL, EM_X86_64) && !is_supported(LARGE, 243));
}

const BASE: u64 = 0x5555_0000;

/// LSB, 10.6.1: an entry that others refer to, and one for each function, with whole addresses.
fn eh_frame(functions: &[(u64, u64, &str, &[u8])]) -> Vec<u8> {
    let mut out = Vec::new();
    for (start, size, augmentation, instructions) in functions {
        // DWARF 5, 6.4.2.2 and 6.4.2.3: the caller's stack is 8 further, and the address to return to is on top.
        let mut common = [
            &[0; 4][..],
            &[1],
            augmentation.as_bytes(),
            &[0, 1, 0x78, 16, 1, 0],
        ]
        .concat();
        common.extend([0x0c, 7, 8, 0x90, 1]);
        common.resize(common.len().next_multiple_of(4), 0);
        out.extend((common.len() as u32).to_le_bytes());
        out.extend(&common);
        let mut entry = (common.len() as u32 + 8).to_le_bytes().to_vec();
        entry.extend(LARGE.words(&[*start, *size]));
        entry.push(0);
        entry.extend(*instructions);
        entry.resize(entry.len().next_multiple_of(4), 0);
        out.extend((entry.len() as u32).to_le_bytes());
        out.extend(entry);
    }
    out.extend([0; 4]);
    out
}

const TEXT: u64 = 0x1000;

fn symbols(f: Format, all: &[(&str, u64, u64, u8)]) -> (Vec<u8>, Vec<u8>) {
    let (mut table, mut names) = (symbol(f, 0, 0, 0, 0, 0), vec![0]);
    for (name, address, size, info) in all {
        table.extend(symbol(f, names.len() as u32, *address, *size, *info, 1));
        names.extend(name.as_bytes());
        names.push(0);
    }
    (table, names)
}

const LOCAL: u8 = 2;
const GLOBAL: u8 = 0x12;
const WEAK: u8 = 0x22;

fn section(name: &'static str, kind: u32, address: u64, data: Vec<u8>) -> SectionSpec {
    let flags = if address == 0 { 0 } else { 2 };
    SectionSpec {
        name,
        kind,
        flags,
        address,
        data,
        ..SectionSpec::default()
    }
}

/// A file with functions of 16 bytes from `TEXT` on.
fn library(names: &[&str], frames: &[(u64, u64, &str, &[u8])], id: &[u8]) -> ElfSpec {
    let mut spec = ElfSpec::new(LARGE, ET_DYN);
    spec.segments = vec![
        (PT_LOAD, 0, Vec::new(), 0x3000),
        (PT_NOTE, NOTE as u64, LARGE.note("GNU", 3, id), 0),
    ];
    let all: Vec<_> = names
        .iter()
        .zip(0..)
        .map(|(name, i)| (*name, TEXT + 16 * i, 16, GLOBAL))
        .collect();
    let (table, strings) = symbols(LARGE, &all);
    spec.sections = vec![
        section(".text", 1, TEXT, vec![0; 16 * names.len()]),
        section(".eh_frame", 1, 0x2000, eh_frame(frames)),
        SectionSpec {
            link: 4,
            entry_size: 24,
            ..section(".symtab", 2, 0, table)
        },
        section(".strtab", 3, 0, strings),
    ];
    spec
}

/// Where the note is in memory, for which these files leave enough space.
const NOTE: usize = 0xf00;

/// Memory with all of a file in it, like the library of the kernel.
fn in_memory(spec: &ElfSpec) -> Vec<u8> {
    let mut data = spec.build();
    assert!(data.len() < NOTE);
    data.resize(0x3000, 0);
    let note = &spec.segments[1].2;
    data[NOTE..NOTE + note.len()].copy_from_slice(note);
    data
}

/// handler, which returns to the trampoline, where the loop was interrupted at its first instruction.
fn with_tables() -> Vec<u8> {
    const PUSHED: &[u8] = &[0x0e, 24];
    const UNDEFINED: &[u8] = &[7, 16];
    let names = ["start", "main", "handler", "restore", "loop"];
    let at = |i: u64| TEXT + 16 * i;
    let frames: &[(u64, u64, &str, &[u8])] = &[
        (at(0), 16, "zR", UNDEFINED),
        (at(1), 16, "zR", PUSHED),
        (at(2), 15, "zR", &[]),
        // glibc begins one byte early, since everybody looks for what is in front of an address to return to.
        (at(3) - 1, 17, "zRS", &[]),
        (at(4), 16, "zR", &[]),
    ];
    let memory = in_memory(&library(&names, frames, b"\x01"));
    let stack = [
        BASE + at(3),
        BASE + at(4),
        BASE + at(1) + 5,
        0,
        0,
        BASE + at(0) + 3,
    ];
    core(
        LARGE,
        EM_X86_64,
        &[(1, x86_64(BASE + at(2) + 1, STACK, 0))],
        &[],
        &[(BASE, memory), (STACK, LARGE.words(&stack))],
    )
}

#[test]
fn tables() {
    let file = with_tables();
    let program = program(&file);
    let module = program.module(BASE + 5).unwrap();
    assert_eq!((module.start, module.end), (BASE, BASE + 0x3000));
    assert_eq!(program.build_id(module), Some(&b"\x01"[..]));
    let thread = program.core.threads().next().unwrap();
    let mut frames = program.frames(&thread);
    let found: Vec<_> = frames
        .by_ref()
        .map(|frame| {
            (
                program.function(module, frame.call()).unwrap(),
                frame.is_activation,
            )
        })
        .collect();
    let expected = [
        ("handler", true),
        ("restore", true),
        ("loop", true),
        ("main", false),
        ("start", false),
    ];
    assert_eq!(found, expected.map(|(name, is)| (String::from(name), is)));
    assert!(!frames.has_failed);
}

/// All that was seen with elfutils: which of several symbols it takes.
#[test]
fn choice_of_symbols() {
    let find = |all: &[(&str, u64, u64, u8)], address: u64| {
        let (table, strings) = symbols(LARGE, all);
        let mut spec = library(&[], &[], b"");
        spec.sections[0].data = vec![0; 0x100];
        spec.sections[2].data = table;
        spec.sections[3].data = strings;
        let file = core(
            LARGE,
            EM_X86_64,
            &[(1, x86_64(0, 0, 0))],
            &[],
            &[(BASE, in_memory(&spec))],
        );
        let program = program(&file);
        let module = program.module(BASE).unwrap();
        program.function(module, BASE + address)
    };
    let some = |name: &str| Some(String::from(name));
    let at = TEXT;

    let nested = [("outer", at, 64, GLOBAL), ("inner", at + 16, 8, LOCAL)];
    assert_eq!(find(&nested, at + 20), some("inner"));
    assert_eq!(find(&nested, at + 30), some("outer"));
    assert_eq!(find(&nested, at + 64), None);

    let same = [
        ("__local", at, 16, LOCAL),
        ("weak", at, 16, WEAK),
        ("one", at, 16, GLOBAL),
        ("two", at, 16, GLOBAL),
    ];
    assert_eq!(find(&same, at + 1), some("one"));
    assert_eq!(find(&same[..2], at + 1), some("weak"));
    assert_eq!(
        find(&[("large", at, 32, GLOBAL), ("small", at, 16, GLOBAL)], at),
        some("small")
    );
    assert_eq!(
        find(
            &[("large", at, 32, GLOBAL), ("small", at, 16, GLOBAL)],
            at + 20
        ),
        some("large")
    );

    // Labels without a size reach to the next symbol, and to the end of the section.
    let labels = [
        ("a", at, 0, LOCAL),
        ("sized", at + 32, 16, LOCAL),
        ("b", at + 64, 0, LOCAL),
        ("c", at + 64, 0, LOCAL),
    ];
    assert_eq!(find(&labels, at + 31), some("a"));
    assert_eq!(find(&labels, at + 50), None);
    assert_eq!(find(&labels, at + 64), some("c"));
    assert_eq!(find(&labels, at + 0x100), some("c"));
    assert_eq!(find(&labels, at + 0x101), None);

    // In the middle of a function only one that more can see counts, and only at its address.
    let middle = |info| [("function", at, 32, LOCAL), ("label", at + 8, 0, info)];
    assert_eq!(find(&middle(LOCAL), at + 8), some("function"));
    assert_eq!(find(&middle(GLOBAL), at + 8), some("label"));
    assert_eq!(find(&middle(GLOBAL), at + 9), some("function"));
}

/// DWARF 4: a unit with a function, in which another one is inlined twice, once without a name for the linker.
fn with_debug_information() -> ElfSpec {
    let abbreviations = [
        // Compilation unit: low_pc addr, high_pc data4
        &[1, 0x11, 1, 0x11, 1, 0x12, 6, 0, 0][..],
        // Function with a name: name string, linkage_name string, inline data1
        &[2, 0x2e, 0, 3, 8, 0x6e, 8, 0x20, 0x0b, 0, 0],
        &[3, 0x2e, 0, 3, 8, 0x20, 0x0b, 0, 0],
        // Function with code: name string, low_pc, high_pc
        &[4, 0x2e, 1, 3, 8, 0x11, 1, 0x12, 6, 0, 0],
        // Block, inlined function: abstract_origin ref4, low_pc, high_pc
        &[5, 0x0b, 1, 0x11, 1, 0x12, 6, 0, 0],
        &[6, 0x1d, 0, 0x31, 0x13, 0x11, 1, 0x12, 6, 0, 0],
        // Namespace
        &[7, 0x39, 1, 0, 0],
        &[0],
    ]
    .concat();
    let range = |start: u64, size: u32| [&start.to_le_bytes()[..], &size.to_le_bytes()].concat();
    let mut info = [&[4, 0, 0, 0, 0, 0, 8, 1][..], &range(TEXT, 0x100)].concat();
    // Offsets are from the length, which is not there yet.
    let first = info.len() as u32 + 4;
    info.extend(b"\x02inline\0_Zinline\0\x01");
    let second = info.len() as u32 + 4;
    info.extend(b"\x03plain\0\x01");
    info.extend(b"\x04outer\0");
    info.extend(range(TEXT, 0x80));
    info.push(5);
    info.extend(range(TEXT, 0x40));
    for (origin, at) in [(first, TEXT + 8), (second, TEXT + 16)] {
        info.push(6);
        info.extend(origin.to_le_bytes());
        info.extend(range(at, 8));
    }
    info.extend([0, 0]);
    info.push(7);
    info.extend(b"\x04hidden\0");
    info.extend(range(TEXT + 0x80, 0x10));
    info.extend([0, 0, 0]);
    let info = [&(info.len() as u32).to_le_bytes()[..], &info].concat();

    let mut spec = library(&["symbol"], &[], b"");
    spec.sections
        .push(section(".debug_abbrev", 1, 0, abbreviations));
    spec.sections.push(section(".debug_info", 1, 0, info));
    spec
}

#[test]
fn debug_information() {
    let spec = with_debug_information();
    let file = core(
        LARGE,
        EM_X86_64,
        &[(1, x86_64(0, 0, 0))],
        &[],
        &[(BASE, in_memory(&spec))],
    );
    let program = program(&file);
    let module = program.module(BASE).unwrap();
    let find = |at: u64| program.function(module, BASE + TEXT + at);
    for (at, name) in [
        (8, "_Zinline"),
        (16, "plain"),
        (24, "outer"),
        (0x50, "outer"),
    ] {
        assert_eq!(find(at).as_deref(), Some(name), "{at:x}");
    }
    // As in elfutils, functions in namespaces have the names of symbols.
    assert_eq!(find(0x80), None);
}

/// A program and its libraries as the dynamic linker sees them, with files in a directory.
struct Linked {
    directory: PathBuf,
    program: PathBuf,
    library: PathBuf,
    /// What the list says: how much to add to addresses in the file, and where the dynamic section is.
    link: [u64; 2],
    /// Which page of the library has its header, as far as it is in the core file.
    page: u64,
    /// Whether the kernel has written a list of files.
    has_files: bool,
}

/// Where the dynamic section of the library is.
const DYNAMIC: u64 = 0x2800;

fn linked_library(id: &[u8]) -> ElfSpec {
    let mut spec = library(&["function"], &[], id);
    let empty = LARGE.words(&[0, 0]);
    spec.segments.push((PT_DYNAMIC, DYNAMIC, empty, 0));
    spec
}

const LIBRARY: u64 = 0x7000_0000;
const HEAP: u64 = 0x6000_0000;

impl Linked {
    fn new() -> Self {
        let directory = PathBuf::from(mkdtemp_malloc(None).unwrap());
        let mut program = library(&["main"], &[], b"program");
        program
            .segments
            .push((PT_INTERP, 0x100, b"/ld.so\0".to_vec(), 0));
        // DT_DEBUG, whose value is only right in memory.
        program
            .segments
            .push((PT_DYNAMIC, 0x2000, LARGE.words(&[21, 0, 0, 0]), 0));
        let linked = Self {
            program: directory.join("program"),
            library: directory.join("library.so.1.2"),
            directory,
            link: [LIBRARY, LIBRARY + DYNAMIC],
            page: LIBRARY,
            has_files: true,
        };
        std::fs::write(&linked.program, program.build()).unwrap();
        linked.write_library(b"library");
        linked
    }

    fn write_library(&self, id: &[u8]) {
        std::fs::write(&self.library, linked_library(id).build()).unwrap();
    }

    /// Only the first pages of the files are in it.
    fn core(&self) -> Vec<u8> {
        let path = |path: &PathBuf| [path.to_str().unwrap().as_bytes(), b"\0"].concat();
        let page = |mut spec: ElfSpec| {
            spec.sections.clear();
            in_memory(&spec)[..0x1000].to_vec()
        };
        // struct r_debug, and struct link_map: address, name, ld, next, previous
        let heap = [
            &LARGE.words(&[1, HEAP + 0x20, 0, 0])[..],
            &LARGE.words(&[BASE, HEAP + 0x80, 0, HEAP + 0x50, 0, 0]),
            &LARGE.words(&[self.link[0], HEAP + 0x88, self.link[1], 0, 0, 0]),
            &[0; 8],
            &path(&self.library),
        ]
        .concat();
        let auxiliary = LARGE.note("CORE", 6, &LARGE.words(&[3, BASE + 64, 0, 0]));
        let library_path = path(&self.library);
        let files = [
            &LARGE.words(&[1, 4096, LIBRARY, LIBRARY + 0x1000, 0])[..],
            &library_path,
        ]
        .concat();
        let files = if self.has_files {
            LARGE.note("CORE", 0x4649_4c45, &files)
        } else {
            Vec::new()
        };
        let mut program = library(&["main"], &[], b"program");
        program
            .segments
            .push((PT_INTERP, 0x100, b"/ld.so\0".to_vec(), 0));
        program
            .segments
            .push((PT_DYNAMIC, 0x2000, LARGE.words(&[21, HEAP, 0, 0]), 0));
        core(
            LARGE,
            EM_X86_64,
            &[(1, x86_64(LIBRARY + TEXT, STACK, 0))],
            &[auxiliary, files],
            &[
                (BASE, page(program)),
                (BASE + 0x2000, LARGE.words(&[21, HEAP, 0, 0])),
                (HEAP, heap),
                (self.page, page(linked_library(b"library"))),
            ],
        )
    }

    /// Modules, and the functions at their first address.
    fn modules(
        &self,
        executable: Option<&str>,
        places: Places,
    ) -> Vec<(String, u64, Option<String>)> {
        let file = self.core();
        let program = Program::new(Elf::parse(&file).unwrap(), executable, places);
        let all = &program.modules;
        all.iter()
            .map(|m| (m.name.clone(), m.start, program.function(m, m.start + TEXT)))
            .collect()
    }
}

impl Drop for Linked {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}

fn module(name: &str, start: u64, function: Option<&str>) -> (String, u64, Option<String>) {
    (name.into(), start, function.map(String::from))
}

#[test]
fn list_of_the_dynamic_linker() {
    let linked = Linked::new();
    let executable = linked.program.to_str();
    let path = linked.library.to_str().unwrap();
    let library = module("library.so.1.2", LIBRARY, Some("function"));
    let program = module("program", BASE, Some("main"));
    assert_eq!(
        linked.modules(executable, Places::default()),
        [library.clone(), program.clone()]
    );
    // Nobody knows where the file of the program is.
    assert_eq!(
        linked.modules(None, Places::default()),
        [module("[pie]", BASE, None), library]
    );

    // Another file with that name, and none at all.
    linked.write_library(b"another one");
    let unknown = module(path, LIBRARY, None);
    assert_eq!(
        linked.modules(executable, Places::default()),
        [unknown.clone(), program.clone()]
    );
    std::fs::remove_file(&linked.library).unwrap();
    assert_eq!(
        linked.modules(executable, Places::default()),
        [unknown, program]
    );
}

/// The addresses in a prelinked library are those where it is. Its file on this computer is another one, and may not be where the list says nothing is.
#[test]
fn prelinked_library() {
    let mut linked = Linked::new();
    linked.link[0] = 0;
    linked.write_library(b"another one");
    let path = linked.library.to_str().unwrap();
    assert_eq!(
        linked.modules(linked.program.to_str(), Places::default()),
        [
            module(path, LIBRARY, None),
            module("program", BASE, Some("main"))
        ]
    );
}

/// The header of a small file is in memory again behind its code, which may be left out of the core file.
#[test]
fn second_copy_of_a_header() {
    let mut linked = Linked::new();
    linked.page = LIBRARY + 0x1000;
    linked.has_files = false;
    std::fs::remove_file(&linked.library).unwrap();
    let modules = linked.modules(linked.program.to_str(), Places::default());
    assert_eq!(modules[0], module("library.so.1.2", LIBRARY, None));
    // Without the list nobody knows better.
    linked.link[1] = 0;
    let modules = linked.modules(linked.program.to_str(), Places::default());
    assert_eq!(modules[0], module("[dso]", LIBRARY + 0x1000, None));
}

/// All pages of a program can be next to each other without being in the order of the file. Its names would be read from the wrong one then.
#[test]
fn whole_file_in_memory() {
    for (is_in_order, name) in [(true, Some("function")), (false, None)] {
        let mut spec = library(&["function"], &[], b"id");
        if !is_in_order {
            spec.segments.push((PT_LOAD, 0x2000, vec![1], 0));
        }
        let registers = [(1, x86_64(0, 0, 0))];
        let memory = [(BASE, in_memory(&spec))];
        let file = core(LARGE, EM_X86_64, &registers, &[], &memory);
        let program = program(&file);
        let found = program.function(&program.modules[0], BASE + TEXT);
        assert_eq!(found.as_deref(), name);
    }
}

/// Without a hash table of the kind that has the number of symbols, the other one leads to it.
#[test]
fn symbols_of_the_dynamic_linker() {
    for (f, size) in [(LARGE, 24), (SMALL, 16)] {
        let (table, names) = symbols(
            f,
            &[
                ("absent", 0, 0, GLOBAL),
                ("one", TEXT, 16, GLOBAL),
                ("two", TEXT + 16, 16, GLOBAL),
            ],
        );
        // Two buckets, of which one is empty. The first symbol in there is the one with number 2, behind a filter of one word.
        let hash = [2, 2, 1, 0].iter().copied();
        let filter = std::iter::repeat_n(0, if f.is_64 { 2 } else { 1 });
        let hash: Vec<_> = hash.chain(filter).chain([0, 2, 0x10, 0x11]).collect();
        let hash: Vec<_> = hash.into_iter().flat_map(|n| f.half(n)).collect();
        assert_eq!(table.len(), 4 * size);
        // The chain has no end, or the names are not in the core file.
        for damage in ["", "chain", "names"] {
            let (mut hash, mut names) = (hash.clone(), names.clone());
            if damage == "chain" {
                let at = hash.len() - 4;
                hash[at..].copy_from_slice(&f.half(0x10));
            } else if damage == "names" {
                names.fill(0);
            }
            let mut spec = ElfSpec::new(f, ET_DYN);
            let [tables, strings, hashes] = [0x400, 0x500, 0x600];
            let dynamic = [
                (6, tables),
                (5, strings),
                (10, names.len() as u64),
                (0x6fff_fef5, hashes),
                (0, 0),
            ];
            let dynamic: Vec<_> = dynamic
                .iter()
                .flat_map(|(a, b)| f.words(&[*a, *b]))
                .collect();
            spec.segments = vec![
                (PT_LOAD, 0, Vec::new(), 0x2000),
                (PT_DYNAMIC, 0x700, dynamic.clone(), 0),
            ];
            let mut memory = spec.build();
            assert!(memory.len() < 0x400);
            memory.resize(0x800, 0);
            for (at, data) in [
                (tables, &table),
                (strings, &names),
                (hashes, &hash),
                (0x700, &dynamic),
            ] {
                let at = at as usize;
                memory[at..at + data.len()].copy_from_slice(data);
            }
            // The table of hashes is the last thing in memory.
            memory.truncate(0x800);
            let end = 0x600 + hash.len();
            let (start, rest) = memory.split_at(0x700);
            let start = &start[..end];
            let (machine, registers) = if f.is_64 {
                (EM_X86_64, x86_64(0, 0, 0))
            } else {
                (EM_386, i386(0, 0, 0))
            };
            let parts = [(BASE, start.to_vec()), (BASE + 0x700, rest.to_vec())];
            let file = core(f, machine, &[(1, registers)], &[], &parts);
            let program = program(&file);
            let name = program.function(&program.modules[0], BASE + TEXT + 20);
            let expected = damage.is_empty().then_some("two");
            assert_eq!(name.as_deref(), expected);
        }
    }
}

#[test]
fn files_in_another_root() {
    let linked = Linked::new();
    let places = |may_leave_root| Places {
        root: Some(linked.directory.join("root")),
        may_leave_root,
        ..Places::default()
    };
    let path = linked.library.to_str().unwrap();
    let root = linked.directory.join("root");
    std::fs::create_dir(&root).unwrap();
    // It has nothing. What is outside counts only if it is asked for.
    let unnamed = module("[pie]", BASE, None);
    assert_eq!(
        linked.modules(None, places(false)),
        [unnamed.clone(), module(path, LIBRARY, None)]
    );
    let outside = module(path, LIBRARY, Some("function"));
    assert_eq!(
        linked.modules(None, places(true)),
        [unnamed.clone(), outside]
    );

    // An absolute link starts in the root as well.
    let inside = root.join(linked.library.strip_prefix("/").unwrap());
    std::fs::create_dir_all(inside.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink("/moved", &inside).unwrap();
    std::fs::rename(&linked.library, root.join("moved")).unwrap();
    let library = module("library.so.1.2", LIBRARY, Some("function"));
    assert_eq!(linked.modules(None, places(false)), [unnamed, library]);
}

/// What strip(1) and objcopy(1) make of a file: GDB, "Debugging Information in Separate Files".
#[test]
fn separate_debug_files() {
    let linked = Linked::new();
    let stripped = |link: &[u8]| {
        let mut spec = library(&[], &[], b"library");
        spec.sections.truncate(2);
        spec.sections
            .push(section(".gnu_debuglink", 1, 0, link.to_vec()));
        std::fs::write(&linked.library, spec.build()).unwrap();
    };
    let debug = linked.directory.join("debug");
    let find = || {
        let places = Places {
            debug: Some(debug.clone()),
            ..Places::default()
        };
        linked.modules(linked.program.to_str(), places)[0].2.clone()
    };
    let file = library(&["separate"], &[], b"library").build();
    let sum = file::crc32(&file);

    let write = |path: PathBuf, contents: &[u8]| {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, contents).unwrap();
    };
    stripped(&[b"x.debug\0", &sum.to_le_bytes()[..]].concat());
    assert_eq!(find(), None);
    let below = debug
        .join(linked.directory.strip_prefix("/").unwrap())
        .join("x.debug");
    for path in [
        linked.directory.join("x.debug"),
        linked.directory.join(".debug/x.debug"),
        below,
        // By the ID, "library" in hexadecimal digits.
        debug.join(".build-id/6c/696272617279.debug"),
    ] {
        write(path.clone(), &file);
        assert_eq!(find().as_deref(), Some("separate"), "{path:?}");
        write(
            path.clone(),
            &library(&["wrong"], &[], b"another one").build(),
        );
        assert_eq!(find(), None, "{path:?}");
    }
}

/// Whatever is in a file, we say something about it, and soon.
#[test]
fn damaged_core_files() {
    let linked = Linked::new();
    let files = [
        linked.core(),
        core(
            LARGE,
            EM_X86_64,
            &[(1, x86_64(BASE + TEXT, STACK, STACK))],
            &[],
            &[
                (
                    BASE,
                    in_memory(&library(&["a", "b"], &[(TEXT, 16, "zR", &[])], b"\x01")),
                ),
                (STACK, LARGE.words(&[BASE + TEXT + 16, STACK + 16, 1, 2])),
            ],
        ),
    ];
    let start = Instant::now();
    for file in files {
        // Every second byte: a test without optimization has to end some day.
        for at in (0..file.len())
            .step_by(2)
            .filter(|at| file[*at] != 0 || at % 16 == 0)
        {
            for value in [0, 1, 0x80, 0xff] {
                let mut file = file.clone();
                file[at] = value;
                let Some(elf) = Elf::parse(&file) else {
                    continue;
                };
                let program = Program::new(elf, linked.program.to_str(), Places::default());
                for thread in program.core.threads().take(4) {
                    for frame in program.frames(&thread).take(64) {
                        if let Some(module) = program.module(frame.call()) {
                            program.function(module, frame.call());
                        }
                    }
                }
            }
        }
    }
    assert!(
        start.elapsed() < Duration::from_secs(120),
        "{:?}",
        start.elapsed()
    );
}

#[test]
fn modules_without_a_name() {
    for (kind, name) in [(ET_EXEC, "[exe]"), (ET_DYN, "[dso]")] {
        let mut spec = library(&[], &[], b"");
        spec.kind = kind;
        let file = core(
            LARGE,
            EM_X86_64,
            &[(1, x86_64(0, 0, 0))],
            &[],
            &[(BASE, in_memory(&spec))],
        );
        assert_eq!(program(&file).modules[0].name, name);
    }
}

/// With overlayfs, the paths in a core file are those of a lower layer, where nobody finds them.
#[test]
fn static_program_with_another_path() {
    let linked = Linked::new();
    let auxiliary = LARGE.note("CORE", 6, &LARGE.words(&[3, BASE + 64, 0, 0]));
    let files = [
        &LARGE.words(&[1, 4096, BASE, BASE + 0x1000, 0])[..],
        b"/nowhere/program\0",
    ]
    .concat();
    let notes = [auxiliary, LARGE.note("CORE", 0x4649_4c45, &files)];
    for (kind, name) in [(ET_EXEC, Some("main")), (ET_DYN, None)] {
        let mut spec = library(&["main"], &[], b"");
        spec.kind = kind;
        spec.segments.pop();
        let id = LARGE.note("GNU", 3, b"id");
        spec.sections.push(section(".note.gnu.build-id", 7, 0, id));
        std::fs::write(&linked.program, spec.build()).unwrap();
        spec.sections.clear();
        let mut page = spec.build();
        page.resize(0x1000, 0);
        let registers = x86_64(BASE + TEXT, STACK, 0);
        let file = core(LARGE, EM_X86_64, &[(1, registers)], &notes, &[(BASE, page)]);
        let elf = Elf::parse(&file).unwrap();
        let program = Program::new(elf, linked.program.to_str(), Places::default());
        let [module] = &program.modules[..] else {
            panic!("{}", program.modules.len())
        };
        assert_eq!(module.name, "/nowhere/program");
        assert_eq!(program.function(module, BASE + TEXT).as_deref(), name);
        assert_eq!(program.build_id(module), None);
    }
}

/// For `fuzz.rs`.
pub fn seeds() -> Vec<Vec<u8>> {
    let stack = LARGE.words(&[STACK + 32, 2, 0, 0, 0, 3]);
    let memory = [
        (BASE, in_memory(&with_debug_information())),
        (STACK, stack.clone()),
    ];
    let small = SMALL.words(&[STACK + 8, 2, STACK + 16, 3, 5, 4]);
    let mask = LARGE.note("LINUX", 0x406, &LARGE.words(&[0, 0xff7f_0000_0000_0000]));
    let registers = x86_64(BASE + TEXT + 9, STACK, STACK);
    vec![
        with_tables(),
        core(LARGE, EM_X86_64, &[(1, registers)], &[], &memory),
        core(
            SMALL,
            EM_386,
            &[(1, i386(1, STACK, STACK))],
            &[],
            &[(STACK, small)],
        ),
        core(
            LARGE,
            EM_AARCH64,
            &[(1, aarch64(1, STACK, STACK, 2))],
            &[mask],
            &[(STACK, stack)],
        ),
        Linked::new().core(),
    ]
}
