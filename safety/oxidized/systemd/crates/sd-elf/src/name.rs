//! Which function an address is in: by the debug information, DWARF 5, or else by the symbols.

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::Path;

use gimli::{
    AttributeValue, DebugInfoOffset, DebuggingInformationEntry, Dwarf, DwarfSections, EndianSlice,
    RunTimeEndian, SectionId, Unit, UnitOffset, UnitSectionOffset,
};

use crate::elf::{Elf, SHF_ALLOC, SHT_DYNSYM, SHT_SYMTAB, string_at};
use crate::file::{File, Places};
use crate::module::{DynamicSymbols, Module};
use crate::section::{Budget, Data, mini_debug_info, section_data};

type Slice<'a> = EndianSlice<'a, RunTimeEndian>;

/// A definition refers to a declaration, and that to another one at most.
const REFERENCES_MAX: usize = 16;

struct Symbol {
    address: u64,
    size: u64,
    /// 0 for one that all can see, 2 for one that only its file can.
    rank: u8,
    /// In the table.
    place: usize,
    /// In which table of `Names` its name is, and where.
    strings: usize,
    name: u32,
}

/// A table of names, in the separate file if there is a `true`.
type Strings = (bool, Data);

/// Debug information, whose sections are in one of the files or decompressed.
struct DebugInfo {
    sections: DwarfSections<Data>,
    supplementary: Option<(File, DwarfSections<Data>)>,
    /// The addresses of each unit, sorted, and where the unit is.
    units: Vec<(u64, u64, usize)>,
}

#[derive(Default)]
pub struct Names {
    debug_file: Option<File>,
    symbols: Vec<Symbol>,
    strings: Vec<Strings>,
    /// Where the symbols up to each one end, at most.
    reach: Vec<u64>,
    debug_info: Option<DebugInfo>,
    /// Whether the debug information is in `debug_file`.
    is_separate: bool,
    /// Many frames are at the same address.
    found: RefCell<HashMap<u64, Option<String>>>,
}

impl Module<'_> {
    pub(crate) fn names(&self, places: &Places, budget: &Budget) -> &Names {
        self.names.get_or_init(|| {
            let Some(elf) = self.elf_with_names(places) else {
                return self
                    .dynamic
                    .as_ref()
                    .map_or_else(Names::default, |d| Names::from_memory(d, budget));
            };
            let path = self.file(places).map(|file| file.path.as_path());
            Names::read(&elf, path, self.build_id(places), places, budget)
        })
    }
}

impl Names {
    pub fn read(
        elf: &Elf<'_>,
        path: Option<&Path>,
        id: Option<&[u8]>,
        places: &Places,
        budget: &Budget,
    ) -> Self {
        let has = |elf: &Elf<'_>, name: &str| elf.section_by_name(name).is_some();
        let has_debug_info = |elf: &Elf<'_>| has(elf, ".debug_info") || has(elf, ".zdebug_info");
        let debug_file = if has_debug_info(elf) {
            None
        } else {
            places.debug_file(elf, path, id)
        };
        let debug = debug_file.as_ref().and_then(File::elf);

        let mut names = Self::default();
        names.add_symbols(elf, SHT_SYMTAB, false, budget);
        if names.symbols.is_empty()
            && let Some(debug) = &debug
        {
            names.add_symbols(debug, SHT_SYMTAB, true, budget);
        }
        if names.symbols.is_empty() {
            names.add_symbols(elf, SHT_DYNSYM, false, budget);
            if let Some(mini) = mini_debug_info(elf, budget)
                && let Some(mini) = Elf::parse(&mini)
            {
                names.add_symbols(&mini, SHT_SYMTAB, false, budget);
                // The file that it was in is gone.
                if let Some((_, data)) = names.strings.last_mut() {
                    *data = Data::Owned(data.bytes(&mini).to_vec());
                }
            }
        }
        names.sort();

        let info = debug
            .as_ref()
            .filter(|debug| has_debug_info(debug))
            .unwrap_or(elf);
        let info_path = debug_file.as_ref().map(|file| file.path.as_path()).or(path);
        let supplementary = info_path.and_then(|path| places.supplementary_file(info, path));
        let debug_info = has_debug_info(info).then(|| DebugInfo::read(info, supplementary, budget));
        Self {
            debug_info,
            is_separate: debug.as_ref().is_some_and(has_debug_info),
            debug_file,
            ..names
        }
    }

    /// For a module whose file is gone, as far as the core file has its symbols for the dynamic linker.
    fn from_memory(dynamic: &DynamicSymbols<'_>, budget: &Budget) -> Self {
        let mut names = Self::default();
        // In a section, or at least in none of the special ones.
        let is_loaded = |section| section != 0 && section < 0xff00;
        read_symbols(
            &mut names.symbols,
            0,
            &dynamic.elf,
            dynamic.entries,
            is_loaded,
            budget,
        );
        // Zeros stand for what was not written to the core file.
        let is_named = |symbol: &Symbol| {
            let name = string_at(dynamic.strings, symbol.name.into());
            name.is_some_and(|name| !name.is_empty())
        };
        names.symbols.retain(is_named);
        names
            .strings
            .push((false, Data::Owned(dynamic.strings.to_vec())));
        names.sort();
        names
    }

    fn add_symbols(&mut self, elf: &Elf<'_>, table: u32, is_debug: bool, budget: &Budget) {
        let Some(section) = elf.sections().find(|s| s.kind == table) else {
            return;
        };
        let names = elf
            .section_by_index(section.link)
            .and_then(|names| elf.section_bytes(&names));
        let Some((entries, names)) = elf.section_bytes(&section).zip(names) else {
            return;
        };
        if section.entry_size != symbol_size(elf) as u64 {
            return;
        }
        let is_loaded: Vec<bool> = elf
            .sections()
            .map(|section| section.flags & SHF_ALLOC != 0)
            .collect();
        let is_loaded = |section| is_loaded.get(section as usize) == Some(&true);
        read_symbols(
            &mut self.symbols,
            self.strings.len(),
            elf,
            entries,
            is_loaded,
            budget,
        );
        self.strings.push((is_debug, Data::part_of(elf, names)));
    }

    fn sort(&mut self) {
        self.symbols.sort_by_key(|symbol| symbol.address);
        self.reach = self
            .symbols
            .iter()
            .scan(0, |reach, symbol| {
                *reach = symbol.end().max(*reach);
                Some(*reach)
            })
            .collect();
    }

    pub fn debug_elf(&self) -> Option<Elf<'_>> {
        self.debug_file.as_ref().and_then(File::elf)
    }

    /// The name for an address in the file, which is the same as before.
    pub fn find(&self, elf: Option<Elf<'_>>, address: u64, budget: &Budget) -> Option<String> {
        if let Some(name) = self.found.borrow().get(&address) {
            return name.clone();
        }
        let debug = self.debug_elf();
        let by_debug_info = |info: &DebugInfo| {
            let elf = debug.filter(|_| self.is_separate).or(elf)?;
            info.find(&elf, address, budget).ok().flatten()
        };
        let by_symbol = || {
            let symbol = self.find_symbol(elf.as_ref(), address, budget)?;
            let (is_debug, strings) = &self.strings[symbol.strings];
            let strings = match strings {
                Data::Owned(strings) => strings,
                strings => strings.bytes(&debug.filter(|_| *is_debug).or(elf)?),
            };
            string_at(strings, symbol.name.into()).map(text)
        };
        let name = self
            .debug_info
            .as_ref()
            .and_then(by_debug_info)
            .or_else(by_symbol);
        self.found.borrow_mut().insert(address, name.clone());
        name
    }

    /// The symbol that an address belongs to, as libdwfl was seen to choose it, at every symbol of several files and at
    /// random addresses.
    fn find_symbol(&self, elf: Option<&Elf<'_>>, address: u64, budget: &Budget) -> Option<&Symbol> {
        let end = self
            .symbols
            .partition_point(|symbol| symbol.address <= address);
        let last = self.group_before(end)?;
        let exact = last
            .iter()
            .filter(|symbol| symbol.address == address)
            .min_by_key(|symbol| symbol.order());
        let mut end_of_group = end;
        while self.reach[..end_of_group]
            .last()
            .is_some_and(|end| *end > address)
            && budget.take(1)
        {
            let group = self.group_before(end_of_group)?;
            let around = group
                .iter()
                .filter(|symbol| address < symbol.end())
                .min_by_key(|symbol| symbol.order());
            if let Some(around) = around {
                // The one at the address only if more can see it.
                return exact
                    .filter(|exact| exact.rank < around.rank)
                    .or(Some(around));
            }
            end_of_group -= group.len();
        }
        if exact.is_some() {
            return exact;
        }
        // One without a size is for what follows it, up to the next one or to the end of the section.
        let without_size = last
            .iter()
            .filter(|symbol| symbol.size == 0)
            .max_by_key(|symbol| (symbol.rank, symbol.place))?;
        let is_same_section =
            |elf| section_at(elf, without_size.address) == section_at(elf, address);
        (self.reach[end - 1] <= without_size.address && elf.is_none_or(is_same_section))
            .then_some(without_size)
    }

    /// The last symbols before an index, all at the same address.
    fn group_before(&self, end: usize) -> Option<&[Symbol]> {
        let symbols = &self.symbols[..end];
        let address = symbols.last()?.address;
        Some(&symbols[symbols.partition_point(|symbol| symbol.address < address)..])
    }
}

impl Symbol {
    fn end(&self) -> u64 {
        self.address.saturating_add(self.size)
    }

    /// What comes first of those at the same address: what more can see, what has a size, and is the smallest one. Then
    /// the order of the table decides.
    fn order(&self) -> (u8, bool, u64, usize) {
        let place = if self.size == 0 {
            usize::MAX - self.place
        } else {
            self.place
        };
        (self.rank, self.size == 0, self.size, place)
    }
}

/// Which section an address is in, or right behind.
fn section_at(elf: &Elf<'_>, address: u64) -> Option<usize> {
    elf.sections()
        .enumerate()
        .filter(|(_, section)| section.flags & SHF_ALLOC != 0 && section.address <= address)
        .max_by_key(|(_, section)| section.address)
        .filter(|(_, section)| address <= section.address.saturating_add(section.size))
        .map(|(i, _)| i)
}

/// gABI, "Symbol Table"
fn read_symbols(
    symbols: &mut Vec<Symbol>,
    strings: usize,
    elf: &Elf<'_>,
    entries: &[u8],
    is_loaded: impl Fn(u64) -> bool,
    budget: &Budget,
) {
    const STB_LOCAL: u64 = 0;
    const STB_WEAK: u64 = 2;
    const STT_SECTION: u64 = 3;
    const STT_FILE: u64 = 4;
    const STT_TLS: u64 = 6;
    for (place, entry) in entries.chunks_exact(symbol_size(elf)).enumerate() {
        if !budget.take(1) {
            break;
        }
        let field = |at: usize, size: usize| elf.number(&entry[at..at + size]);
        let (info, section, address, size) = if elf.is_64 {
            (field(4, 1), field(6, 2), field(8, 8), field(16, 8))
        } else {
            (field(12, 1), field(14, 2), field(4, 4), field(8, 4))
        };
        let name = field(0, 4) as u32;
        let is_function_or_data = !matches!(info & 15, STT_SECTION | STT_FILE | STT_TLS);
        if name != 0 && is_function_or_data && is_loaded(section) {
            symbols.push(Symbol {
                address,
                size,
                rank: match info >> 4 {
                    STB_LOCAL => 2,
                    STB_WEAK => 1,
                    _ => 0,
                },
                place,
                strings,
                name,
            });
        }
    }
}

fn symbol_size(elf: &Elf<'_>) -> usize {
    if elf.is_64 { 24 } else { 16 }
}

impl DebugInfo {
    fn read(elf: &Elf<'_>, supplementary: Option<File>, budget: &Budget) -> Self {
        let load = |elf: &Elf<'_>| {
            DwarfSections::load(|id: SectionId| {
                let is_needed = matches!(
                    id,
                    SectionId::DebugAbbrev
                        | SectionId::DebugAddr
                        | SectionId::DebugInfo
                        | SectionId::DebugLine
                        | SectionId::DebugLineStr
                        | SectionId::DebugRanges
                        | SectionId::DebugRngLists
                        | SectionId::DebugStr
                        | SectionId::DebugStrOffsets
                );
                let data = is_needed
                    .then(|| section_data(elf, id.name(), budget))
                    .flatten();
                Ok::<_, std::convert::Infallible>(data.unwrap_or_default())
            })
            .unwrap_or_else(|e| match e {})
        };
        let mut info = Self {
            sections: load(elf),
            supplementary: supplementary.and_then(|file| {
                let sections = load(&file.elf()?);
                Some((file, sections))
            }),
            units: Vec::new(),
        };
        info.units = info.read_units(elf, budget);
        info
    }

    /// With the same file as before.
    fn dwarf<'a>(&'a self, elf: &Elf<'a>) -> Dwarf<Slice<'a>> {
        let mut dwarf = self
            .sections
            .borrow(|data| EndianSlice::new(data.bytes(elf), elf.endian));
        if let Some((file, sections)) = &self.supplementary
            && let Some(elf) = file.elf()
        {
            dwarf.set_sup(sections.borrow(|data| EndianSlice::new(data.bytes(&elf), elf.endian)));
        }
        dwarf
    }

    fn read_units(&self, elf: &Elf<'_>, budget: &Budget) -> Vec<(u64, u64, usize)> {
        let dwarf = self.dwarf(elf);
        let mut units = Vec::new();
        let mut headers = dwarf.units();
        while let Ok(Some(header)) = headers.next() {
            let Some(offset) = header.debug_info_offset() else {
                continue;
            };
            let Ok(mut ranges) = dwarf.unit(header).and_then(|unit| dwarf.unit_ranges(&unit))
            else {
                continue;
            };
            while budget.take(1)
                && let Ok(Some(range)) = ranges.next()
            {
                if range.begin < range.end {
                    units.push((range.begin, range.end, offset.0));
                }
            }
        }
        units.sort_unstable();
        units
    }

    /// The name of the innermost function that has one.
    fn find(&self, elf: &Elf<'_>, address: u64, budget: &Budget) -> gimli::Result<Option<String>> {
        let end = self.units.partition_point(|unit| unit.0 <= address);
        let unit = self.units[..end]
            .iter()
            .rev()
            .take_while(|_| budget.take(1))
            .find(|unit| address < unit.1);
        let Some((_, _, offset)) = unit else {
            return Ok(None);
        };
        let dwarf = self.dwarf(elf);
        let header = dwarf
            .debug_info
            .header_from_offset(DebugInfoOffset(*offset))?;
        let unit = dwarf.unit(header)?;

        let mut entries = unit.entries();
        // The first one is the unit.
        entries.next_dfs()?;
        let mut is_left = entries.next_dfs()?.is_some();
        // How deep an entry has to be to be in the scopes that were found.
        let mut depth = 1;
        let mut functions = Vec::new();
        while is_left
            && budget.take(1)
            && let Some(current) = entries.current().filter(|current| current.depth() >= depth)
        {
            let scope = scope(&dwarf, &unit, current, address, budget)?;
            if scope == Scope::Inside {
                depth = current.depth() + 1;
                if current.tag() != gimli::DW_TAG_lexical_block {
                    functions.push(current.offset());
                }
            }
            is_left = scope == Scope::Outside && entries.next_sibling()?.is_some()
                || entries.next_dfs()?.is_some();
        }
        for offset in functions.into_iter().rev() {
            for name in [
                gimli::DW_AT_MIPS_linkage_name,
                gimli::DW_AT_linkage_name,
                gimli::DW_AT_name,
            ] {
                if let Some(name) = attribute(&dwarf, &unit, offset, name, budget)? {
                    return Ok(Some(name));
                }
            }
        }
        Ok(None)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Scope {
    Inside,
    Outside,
    /// It has no addresses itself, but may have functions in it.
    Unknown,
}

/// DWARF 5, 3.3 and 3.5. libdw does not look for functions in namespaces, so that these have the name of their symbol, and
/// neither do we.
fn scope<'a>(
    dwarf: &Dwarf<Slice<'a>>,
    unit: &Unit<Slice<'a>>,
    entry: &DebuggingInformationEntry<Slice<'a>>,
    address: u64,
    budget: &Budget,
) -> gimli::Result<Scope> {
    if !matches!(
        entry.tag(),
        gimli::DW_TAG_subprogram
            | gimli::DW_TAG_inlined_subroutine
            | gimli::DW_TAG_entry_point
            | gimli::DW_TAG_lexical_block
    ) {
        return Ok(Scope::Outside);
    }
    let mut ranges = dwarf.die_ranges(unit, entry)?;
    let mut scope = Scope::Unknown;
    while budget.take(1)
        && let Some(range) = ranges.next()?
    {
        if (range.begin..range.end).contains(&address) {
            return Ok(Scope::Inside);
        }
        scope = Scope::Outside;
    }
    Ok(scope)
}

/// DWARF 5, 2.13.2 and 3.3.8.1: an entry has the attributes of its specification and of its abstract origin.
fn attribute(
    dwarf: &Dwarf<Slice<'_>>,
    unit: &Unit<Slice<'_>>,
    offset: UnitOffset,
    name: gimli::DwAt,
    budget: &Budget,
) -> gimli::Result<Option<String>> {
    let mut entry = unit.entry(offset)?;
    // What it refers to may be in another unit, or in the file of dwz(1).
    let mut other: Option<(bool, Unit<Slice<'_>>)> = None;
    let of = |is_sup| dwarf.sup().filter(|_| is_sup).unwrap_or(dwarf);
    for _ in 0..REFERENCES_MAX {
        let (is_sup, current) = other
            .as_ref()
            .map_or((false, unit), |(is_sup, unit)| (*is_sup, unit));
        if let Some(value) = entry.attr_value(name) {
            let name = of(is_sup).attr_string(current, value)?;
            return Ok(Some(text(name.slice())));
        }
        let (is_sup, target) = match entry
            .attr_value(gimli::DW_AT_abstract_origin)
            .or_else(|| entry.attr_value(gimli::DW_AT_specification))
        {
            Some(AttributeValue::UnitRef(offset)) => {
                entry = current.entry(offset)?;
                continue;
            }
            Some(AttributeValue::DebugInfoRef(offset)) => (is_sup, offset),
            Some(AttributeValue::DebugInfoRefSup(offset)) => (true, offset),
            _ => return Ok(None),
        };
        let found = unit_at(of(is_sup), target, budget)?;
        let Some(unit_offset) = UnitSectionOffset(target.0).to_unit_offset(&found) else {
            return Ok(None);
        };
        entry = found.entry(unit_offset)?;
        other = Some((is_sup, found));
    }
    Ok(None)
}

/// As much of a name as anybody wants to read.
fn text(name: &[u8]) -> String {
    const NAME_MAX: usize = 1 << 20;
    String::from_utf8_lossy(&name[..name.len().min(NAME_MAX)]).into_owned()
}

fn unit_at<'a>(
    dwarf: &Dwarf<Slice<'a>>,
    offset: DebugInfoOffset,
    budget: &Budget,
) -> gimli::Result<Unit<Slice<'a>>> {
    let mut headers = dwarf.units();
    while budget.take(1)
        && let Some(header) = headers.next()?
    {
        if let Some(start) = header.debug_info_offset()
            && (start.0..start.0 + header.length_including_self()).contains(&offset.0)
        {
            return dwarf.unit(header);
        }
    }
    Err(gimli::Error::NoEntryAtGivenOffset(offset.0 as u64))
}
