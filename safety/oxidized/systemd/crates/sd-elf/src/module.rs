//! What was in the memory of the program: itself, its libraries, and the one of the kernel.
//!
//! The dynamic linker has a list, `struct r_debug` and `struct link_map` in <link.h>, that the entry `DT_DEBUG` of the
//! dynamic section points to. What is not in there, or has no file any more, is recognized by the header of ELF at the
//! start of a segment. Names, order and sizes are what libdwfl was seen to make of it.

use std::cell::OnceCell;
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use crate::core::{Core, MappedFile};
use crate::elf::{
    ET_DYN, ET_EXEC, Elf, PT_DYNAMIC, PT_INTERP, PT_LOAD, PT_NOTE, build_id, string_at,
};
use crate::file::{File, Places};
use crate::frame::FrameTables;
use crate::name::Names;

const DT_NULL: u64 = 0;
const DT_HASH: u64 = 4;
const DT_STRTAB: u64 = 5;
const DT_SYMTAB: u64 = 6;
const DT_STRSZ: u64 = 10;
const DT_SONAME: u64 = 14;
const DT_DEBUG: u64 = 21;
const DT_GNU_HASH: u64 = 0x6fff_fef5;

/// More than anybody has loaded. The list may be a circle, and a file may be in memory as often as Linux allows it.
const MODULES_MAX: usize = 10_000;

/// Where a page starts that has this address. Larger pages do not matter, since the first segment starts with one.
const PAGE_SIZE: u64 = 4096;

pub struct Module<'a> {
    pub name: String,
    pub start: u64,
    pub end: u64,
    /// What to add to an address in the file.
    pub bias: u64,
    /// As it was in memory.
    id: Option<Vec<u8>>,
    /// The executable, if this is the program and nobody else knows where it is.
    executable: Option<File>,
    /// Memory that has all pages of the file.
    image: Option<Elf<'a>>,
    /// Whether they are not in the order of the file, so that a table which is not loaded would be read from the wrong page.
    is_out_of_order: bool,
    /// What memory has of a file otherwise.
    pub(crate) dynamic: Option<DynamicSymbols<'a>>,
    /// From the list of the dynamic linker, whose file was opened then.
    file: OnceCell<Option<File>>,
    pub(crate) names: OnceCell<Names>,
    pub(crate) frames: OnceCell<FrameTables>,
}

/// The symbols for the dynamic linker.
pub(crate) struct DynamicSymbols<'a> {
    /// Only the header.
    pub elf: Elf<'a>,
    pub entries: &'a [u8],
    pub strings: &'a [u8],
}

/// What is known from the header at the start of a segment.
struct Image<'a> {
    elf: Elf<'a>,
    /// In the list of the dynamic linker, if that has one
    name: Option<String>,
    start: u64,
    end: u64,
    bias: u64,
}

impl<'a> Image<'a> {
    fn read(core: &Core<'a>, start: u64) -> Option<Self> {
        let elf = Elf::parse(core.memory(start)?)?;
        if !matches!(elf.kind, ET_EXEC | ET_DYN) || elf.is_64 != core.elf.is_64 {
            return None;
        }
        let (address, end) = extent(&elf)?;
        let bias = start.wrapping_sub(address);
        Some(Self {
            elf,
            name: None,
            start,
            end: end.checked_next_multiple_of(PAGE_SIZE)?.wrapping_add(bias),
            bias,
        })
    }

    /// Looks for it in the list, sorted by the biases. A small file is in memory twice from its start, and if the first one is not in the core file the list still
    /// knows where that was.
    fn place(&mut self, links: &[Link<'_>]) -> Option<()> {
        let first = self.start.wrapping_sub(self.bias);
        let dynamic = self.elf.segment(PT_DYNAMIC)?.address;
        let i = links.partition_point(|link| link.bias <= self.bias);
        let link = &links[i.checked_sub(1)?];
        let size = self.end - self.start;
        if link.dynamic != dynamic.wrapping_add(link.bias) || self.bias - link.bias >= size {
            return None;
        }
        self.bias = link.bias;
        self.start = first.wrapping_add(link.bias);
        self.end = self.start.wrapping_add(size);
        let path = Path::new(OsStr::from_bytes(link.path));
        self.name = Some(file_name(path)).filter(|name| !name.is_empty());
        Some(())
    }

    /// The part of memory that a segment is in.
    fn memory(&self, core: &Core<'a>, address: u64, size: u64) -> Option<&'a [u8]> {
        core.memory(address.wrapping_add(self.bias))?
            .get(..usize::try_from(size).ok()?)
    }

    fn build_id(&self, core: &Core<'a>) -> Option<Vec<u8>> {
        self.elf
            .segments()
            .filter(|s| s.kind == PT_NOTE)
            .filter_map(|s| self.memory(core, s.address, s.file_size))
            .find_map(|bytes| build_id(self.elf.endian, bytes))
            .map(<[u8]>::to_vec)
    }

    fn soname(&self, core: &Core<'a>) -> Option<String> {
        let strings = self.dynamic_memory(core, DT_STRTAB)?;
        path_text(string_at(strings, self.dynamic_entry(core, DT_SONAME)?)?)
    }

    fn dynamic_entry(&self, core: &Core<'a>, tag: u64) -> Option<u64> {
        let dynamic = self.elf.segment(PT_DYNAMIC)?;
        let dynamic = self.memory(core, dynamic.address, dynamic.memory_size)?;
        dynamic_entries(&self.elf, dynamic)
            .find(|e| e.0 == tag)
            .map(|e| e.1)
    }

    /// From where an entry points to.
    fn dynamic_memory(&self, core: &Core<'a>, tag: u64) -> Option<&'a [u8]> {
        let address = self.dynamic_entry(core, tag)?;
        // glibc adds the bias to these addresses, except for the library of the kernel.
        core.memory(address)
            .filter(|_| (self.start..self.end).contains(&address))
            .or_else(|| core.memory(address.wrapping_add(self.bias)))
    }

    /// The number of symbols by the hash table of GNU: that of the last one in the last chain, whose hash has its lowest bit set. In front of these are some
    /// that nobody looks for.
    fn gnu_symbols(&self, table: &[u8]) -> Option<u64> {
        let number = |i: usize| {
            let at = i.checked_mul(4)?;
            Some(self.elf.number(table.get(at..at.checked_add(4)?)?))
        };
        let (buckets, first) = (number(0)?, number(1)?);
        let filter = usize::try_from(number(2)?).ok()?;
        let filter_size = filter.checked_mul(self.elf.word_size() / 4)?;
        let buckets_start = filter_size.checked_add(4)?;
        let chains_start = buckets_start.checked_add(usize::try_from(buckets).ok()?)?;
        let mut last = 0;
        for i in buckets_start..chains_start {
            last = last.max(number(i)?);
        }
        let Some(mut at) = last.checked_sub(first) else {
            return Some(first);
        };
        while number(chains_start.checked_add(usize::try_from(at).ok()?)?)? & 1 == 0 {
            at += 1;
        }
        Some(first + at + 1)
    }

    fn dynamic_symbols(&self, core: &Core<'a>) -> Option<DynamicSymbols<'a>> {
        // gABI, "Hash Table": the number of chains is the one of symbols.
        let count = match self.dynamic_memory(core, DT_HASH) {
            Some(table) => self.elf.number(table.get(4..8)?),
            None => self.gnu_symbols(self.dynamic_memory(core, DT_GNU_HASH)?)?,
        };
        let size = count.checked_mul(if self.elf.is_64 { 24 } else { 16 })?;
        let strings = self.dynamic_memory(core, DT_STRTAB)?;
        Some(DynamicSymbols {
            elf: self.elf,
            entries: self
                .dynamic_memory(core, DT_SYMTAB)?
                .get(..usize::try_from(size).ok()?)?,
            strings: strings.get(..usize::try_from(self.dynamic_entry(core, DT_STRSZ)?).ok()?)?,
        })
    }
}

/// Where the first page of a file is, and where its last segment ends.
fn extent(elf: &Elf<'_>) -> Option<(u64, u64)> {
    let mut segments = elf.segments().filter(|s| s.kind == PT_LOAD);
    let first = segments.next()?;
    let end = segments.map(|s| s.end()).fold(first.end(), u64::max);
    Some((first.address & !(PAGE_SIZE - 1), end))
}

fn dynamic_entries(elf: &Elf<'_>, bytes: &[u8]) -> impl Iterator<Item = (u64, u64)> {
    let size = elf.word_size();
    bytes
        .chunks_exact(2 * size)
        .map(move |entry| (elf.number(&entry[..size]), elf.number(&entry[size..])))
        .take_while(|(tag, _)| *tag != DT_NULL)
}

impl<'a> Module<'a> {
    fn new(name: String, start: u64, end: u64, bias: u64, build_id: Option<Vec<u8>>) -> Self {
        Self {
            name,
            start,
            end,
            bias,
            id: build_id,
            executable: None,
            image: None,
            is_out_of_order: false,
            dynamic: None,
            file: OnceCell::new(),
            names: OnceCell::new(),
            frames: OnceCell::new(),
        }
    }

    pub fn contains(&self, address: u64) -> bool {
        (self.start..self.end).contains(&address)
    }

    /// The file, which is looked for when somebody asks for it, or what memory has of it.
    pub fn elf(&self, places: &Places) -> Option<Elf<'_>> {
        self.file(places).and_then(File::elf).or(self.image)
    }

    /// The same if it has its tables of names, which are not loaded.
    pub(crate) fn elf_with_names(&self, places: &Places) -> Option<Elf<'_>> {
        let image = self.image.filter(|_| !self.is_out_of_order);
        self.file(places).and_then(File::elf).or(image)
    }

    /// Not that of `executable`: libdwfl was seen to ask for it later.
    pub fn build_id(&self, places: &Places) -> Option<&[u8]> {
        self.id
            .as_deref()
            .or_else(|| self.own_file(places)?.elf()?.build_id())
    }

    pub fn file(&self, places: &Places) -> Option<&File> {
        self.own_file(places).or(self.executable.as_ref())
    }

    fn own_file(&self, places: &Places) -> Option<&File> {
        let found = self.file.get_or_init(|| self.find_file(places));
        found.as_ref()
    }

    fn find_file(&self, places: &Places) -> Option<File> {
        Some(Path::new(&self.name))
            .filter(|path| path.is_absolute())
            .and_then(|path| {
                places
                    .open(path)
                    .or_else(|| places.open_outside(path))
                    .filter(|file| self.fits(file))
            })
            .or_else(|| places.program_by_build_id(self.id.as_deref()?))
    }

    /// Whether a file is the one that was in memory, as far as anybody can tell.
    fn fits(&self, file: &File) -> bool {
        let of_file = file.elf().and_then(|elf| elf.build_id());
        of_file.is_none() || self.id.is_none() || of_file == self.id.as_deref()
    }
}

/// An entry of the list of the dynamic linker.
struct Link<'a> {
    bias: u64,
    path: &'a [u8],
    /// Where its dynamic section is.
    dynamic: u64,
}

impl Link<'_> {
    /// Whether this can be the file. That of a prelinked library has other addresses if it is not the same one, and may be over everything else.
    fn fits(&self, elf: &Elf<'_>) -> bool {
        let dynamic = elf.segment(PT_DYNAMIC);
        dynamic.is_some_and(|s| s.address.wrapping_add(self.bias) == self.dynamic)
    }
}

/// <link.h>, for a process that has a list.
fn links<'a>(core: &Core<'a>, program: &Elf<'_>, bias: u64) -> Option<Vec<Link<'a>>> {
    let dynamic = program.segment(PT_DYNAMIC)?;
    let dynamic_size = usize::try_from(dynamic.memory_size).ok()?;
    let bytes = core.memory(dynamic.address.wrapping_add(bias))?;
    let bytes = &bytes[..bytes.len().min(dynamic_size)];
    let debug = dynamic_entries(&core.elf, bytes)
        .find(|(tag, _)| *tag == DT_DEBUG)?
        .1;
    let size = core.elf.word_size() as u64;
    // `r_version` is an int, with space behind it.
    let mut next = core.word(debug.checked_add(size)?)?;
    let mut links = Vec::new();
    while next != 0 && links.len() < MODULES_MAX {
        let field = |i: u64| core.word(next.checked_add(i * size)?);
        let fields = || Some((field(0)?, field(1)?, field(2)?, field(3)?));
        let Some((bias, name, dynamic, following)) = fields() else {
            break;
        };
        let path = core.memory(name).and_then(|bytes| string_at(bytes, 0));
        links.push(Link {
            bias,
            path: path.unwrap_or_default(),
            dynamic,
        });
        next = following;
    }
    Some(links)
}

/// The program itself, whose headers are in memory or in the file that somebody says it is.
fn program_bias(core: &Core<'_>, elf: &Elf<'_>) -> Option<u64> {
    const PT_PHDR: u32 = 6;
    let address = core.program_headers?;
    let in_file = elf.segment(PT_PHDR).map(|s| s.address).or_else(|| {
        // Right behind the header, in the first page.
        let first = elf.segments().find(|s| s.kind == PT_LOAD)?;
        Some(
            first
                .address
                .wrapping_sub(first.offset)
                .wrapping_add(if elf.is_64 { 64 } else { 52 }),
        )
    })?;
    Some(address.wrapping_sub(in_file))
}

/// Longer than Linux allows is no path.
fn path_text(path: &[u8]) -> Option<String> {
    (path.len() < libc::PATH_MAX as usize).then(|| String::from_utf8_lossy(path).into_owned())
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned()
}

/// A module of the list, or the program, whose file is there.
fn with_file<'a>(
    images: &[Image<'a>],
    core: &Core<'a>,
    file: File,
    bias: u64,
) -> Option<Module<'a>> {
    let elf = file.elf()?;
    let (start, end) = extent(&elf)?;
    let start = start.wrapping_add(bias);
    let id = images
        .iter()
        .find(|image| image.start == start)
        .and_then(|image| image.build_id(core));
    let mut module = Module::new(
        file_name(&file.path),
        start,
        end.wrapping_add(bias),
        bias,
        id,
    );
    if !module.fits(&file) {
        return None;
    }
    module.id = module.id.or_else(|| elf.build_id().map(<[u8]>::to_vec));
    let _ = module.file.set(Some(file));
    Some(module)
}

/// All modules, in the order of libdwfl: those that are only known from memory, and then the list from its end.
pub fn find<'a>(core: &Core<'a>, executable: Option<&str>, places: &Places) -> Vec<Module<'a>> {
    let mut images: Vec<_> = core
        .segments()
        .iter()
        .filter_map(|s| Image::read(core, s.address))
        .take(MODULES_MAX)
        .collect();

    let executable = executable.and_then(|path| {
        let file = places.open(Path::new(path))?;
        let bias = program_bias(core, &file.elf()?)?;
        Some((file, bias))
    });
    let program = executable
        .as_ref()
        .and_then(|(file, bias)| Some((file.elf()?, *bias)));
    // Without an interpreter, a program is taken for what is in memory, as if nobody had said where its file is.
    let is_dynamic = |elf: &Elf<'_>| elf.segment(PT_INTERP).is_some();
    let program = program.filter(|(elf, _)| is_dynamic(elf)).or_else(|| {
        images
            .iter()
            .filter(|image| is_dynamic(&image.elf))
            .find(|image| program_bias(core, &image.elf) == Some(image.bias))
            .map(|image| (image.elf, image.bias))
    });
    let mut links = program
        .and_then(|(elf, bias)| links(core, &elf, bias))
        .unwrap_or_default();

    let mut linked = Vec::new();
    // The first one is the program, without a name.
    for link in links.iter().skip(1).rev() {
        let path = Path::new(OsStr::from_bytes(link.path));
        if path.is_absolute()
            && let Some(file) = places.open(path)
            && file.elf().is_some_and(|elf| link.fits(&elf))
        {
            linked.extend(with_file(&images, core, file, link.bias));
        }
    }
    links.sort_by_key(|link| link.bias);
    for image in &mut images {
        image.place(&links);
    }
    images.sort_by_key(|image| image.start);

    let mut of_program = executable.and_then(|(file, bias)| with_file(&images, core, file, bias));
    linked.extend(
        of_program.take_if(|module| module.elf(places).is_some_and(|elf| is_dynamic(&elf))),
    );

    let mut files = core.mapped_files();
    files.sort_by_key(|file| file.start);
    let mut linked_from: Vec<_> = linked
        .iter()
        .map(|module| (module.start, module.end))
        .collect();
    linked_from.sort_unstable();
    let mut modules: Vec<Module<'a>> = Vec::new();
    for image in &images {
        let i = linked_from.partition_point(|(start, _)| *start <= image.start);
        let is_linked = i
            .checked_sub(1)
            .is_some_and(|i| image.start < linked_from[i].1);
        if is_linked
            || modules
                .last()
                .is_some_and(|module| module.contains(image.start))
        {
            continue;
        }
        let mut module = from_image(core, image, &files);
        // libdwfl was seen to do this for ET_EXEC only.
        if image.elf.kind == ET_EXEC
            && let Some(program) = of_program.take_if(|program| program.start == module.start)
        {
            module.executable = program.file.into_inner().flatten();
        }
        modules.push(module);
    }
    modules.extend(linked);
    modules
}

fn from_image<'a>(core: &Core<'a>, image: &Image<'a>, files: &[MappedFile<'_>]) -> Module<'a> {
    let i = files.partition_point(|file| file.start <= image.start);
    let name = i
        .checked_sub(1)
        .map(|i| &files[i])
        .filter(|file| image.start < file.end)
        .and_then(|file| path_text(file.path))
        .or_else(|| image.name.clone())
        .or_else(|| image.soname(core))
        .unwrap_or_else(|| {
            String::from(match image.elf.kind {
                ET_EXEC => "[exe]",
                _ if image.elf.segment(PT_INTERP).is_some() => "[pie]",
                _ => "[dso]",
            })
        });
    let mut module = Module::new(
        name,
        image.start,
        image.end,
        image.bias,
        image.build_id(core),
    );
    let size = usize::try_from(image.end.wrapping_sub(image.start)).unwrap_or(usize::MAX);
    let first = image.start.wrapping_sub(image.bias);
    let mut segments = image.elf.segments().filter(|s| s.kind == PT_LOAD);
    module.is_out_of_order = !segments.all(|s| s.address.wrapping_sub(s.offset) == first);
    if image.elf.data.len() >= size {
        module.image = Some(image.elf);
    }
    if module.image.is_none() || module.is_out_of_order {
        module.dynamic = image.dynamic_symbols(core);
    }
    module
}
