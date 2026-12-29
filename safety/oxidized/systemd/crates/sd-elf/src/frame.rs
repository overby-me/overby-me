//! From one frame of a stack to its caller: with the tables of DWARF 5, 6.4, or of the Linux Standard Base for
//! `.eh_frame`, or else by the frame pointer that the ABI describes.

use gimli::{
    BaseAddresses, CfaRule, CieOrFde, DebugFrame, EhFrame, EndianSlice, EvaluationResult,
    FrameDescriptionEntry, Location, Pointer, Register, RegisterRule, RunTimeEndian, UnwindContext,
    UnwindExpression, UnwindSection, UnwindTableRow, Value,
};

use crate::core::Core;
use crate::elf::{EM_386, EM_AARCH64, Elf, PT_GNU_EH_FRAME, PT_LOAD};
use crate::file::Places;
use crate::module::Module;
use crate::section::{Budget, Data, section_data};

type Slice<'a> = EndianSlice<'a, RunTimeEndian>;

const REGISTERS_MAX: usize = 35;

/// The numbers of DWARF: psABI for x86-64, figure 3.36, and "DWARF for the Arm 64-bit Architecture", 4.1.
struct Architecture {
    stack: usize,
    frame: usize,
    /// Where a function finds the address to return to, if not on the stack.
    link: Option<usize>,
    /// What a function has to leave as it was, so that no rule for it means that it did.
    preserved: &'static [usize],
}

const X86_64: Architecture = Architecture {
    stack: 7,
    frame: 6,
    link: None,
    preserved: &[3, 6, 12, 13, 14, 15],
};

const AARCH64: Architecture = Architecture {
    stack: 31,
    frame: 29,
    link: Some(30),
    preserved: &[19, 20, 21, 22, 23, 24, 25, 26, 27, 28, 29, 30],
};

/// psABI, Intel386, 2.2.1 and table 2.14.
const I386: Architecture = Architecture {
    stack: 4,
    frame: 5,
    link: None,
    preserved: &[3, 5, 6, 7],
};

fn architecture(machine: u16) -> &'static Architecture {
    match machine {
        EM_AARCH64 => &AARCH64,
        EM_386 => &I386,
        _ => &X86_64,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Registers {
    /// Those that nobody knows any more are missing.
    values: [Option<u64>; REGISTERS_MAX],
    pub pc: u64,
}

impl Registers {
    /// In the order of DWARF, with the program counter at the end.
    pub fn new(words: &[u64]) -> Self {
        let mut values = [None; REGISTERS_MAX];
        let (pc, others) = words.split_last().unwrap_or((&0, &[]));
        for (value, word) in values.iter_mut().zip(others) {
            *value = Some(*word);
        }
        Self { values, pc: *pc }
    }

    fn get(&self, register: Register) -> Option<u64> {
        self.values.get(usize::from(register.0)).copied().flatten()
    }
}

#[derive(Clone, Debug)]
pub struct Frame {
    pub registers: Registers,
    /// The program was interrupted here. In other frames the address is behind the call.
    pub is_activation: bool,
}

impl Frame {
    pub fn pc(&self) -> u64 {
        self.registers.pc
    }

    /// An address in the instruction that the frame is at.
    pub fn call(&self) -> u64 {
        self.pc().wrapping_sub(u64::from(!self.is_activation))
    }
}

/// An entry of a section, for the addresses from `start` to before `end`.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Entry {
    start: u64,
    end: u64,
    offset: usize,
    is_trampoline: bool,
}

struct Index(Vec<Entry>);

impl Index {
    fn find(&self, address: u64) -> Option<Entry> {
        let i = self.0.partition_point(|entry| entry.start <= address);
        let entry = self.0.get(i.checked_sub(1)?)?;
        (address < entry.end).then_some(*entry)
    }
}

struct Table {
    data: Data,
    index: Index,
}

/// `.eh_frame` and `.debug_frame` of a module, with the addresses of the file.
pub struct FrameTables {
    eh_frame: Option<(Table, BaseAddresses)>,
    debug_frame: Option<Table>,
    /// Whether `debug_frame` is in the separate file.
    is_separate: bool,
}

fn index<'a, S>(section: &S, bases: &BaseAddresses, budget: &Budget) -> Index
where
    S: UnwindSection<Slice<'a>>,
{
    let mut found = Vec::new();
    let mut entries = section.entries(bases);
    while budget.take(1)
        && let Ok(Some(entry)) = entries.next()
    {
        if let CieOrFde::Fde(partial) = entry
            && let Ok(fde) = partial.parse(S::cie_from_offset)
            && fde.initial_address() < fde.end_address()
        {
            found.push(Entry {
                start: fde.initial_address(),
                end: fde.end_address(),
                offset: fde.offset(),
                is_trampoline: fde.is_signal_trampoline(),
            });
        }
    }
    found.sort_unstable();
    Index(found)
}

impl FrameTables {
    fn find(&self, address: u64) -> Option<Entry> {
        let eh_frame = self
            .eh_frame
            .as_ref()
            .and_then(|(table, _)| table.index.find(address));
        eh_frame.or_else(|| self.debug_frame.as_ref()?.index.find(address))
    }

    fn read(elf: &Elf<'_>, debug: Option<&Elf<'_>>, budget: &Budget) -> Self {
        let read_debug_frame = |elf: &Elf<'_>| {
            let data = section_data(elf, ".debug_frame", budget)?;
            let mut section = DebugFrame::new(data.bytes(elf), elf.endian);
            section.set_address_size(elf.word_size() as u8);
            let index = index(&section, &BaseAddresses::default(), budget);
            Some(Table { data, index })
        };
        let separate = debug.and_then(read_debug_frame);
        Self {
            eh_frame: read_eh_frame(elf, budget),
            is_separate: separate.is_some(),
            debug_frame: separate.or_else(|| read_debug_frame(elf)),
        }
    }
}

fn read_eh_frame(elf: &Elf<'_>, budget: &Budget) -> Option<(Table, BaseAddresses)> {
    let header = elf.segment(PT_GNU_EH_FRAME);
    let mut bases = BaseAddresses::default();
    if let Some(header) = header {
        bases = bases.set_eh_frame_hdr(header.address);
    }
    let (address, data) = match elf.section_by_name(".eh_frame") {
        Some(section) => (section.address, elf.section_bytes(&section)?),
        // LSB, 10.6.2: the table of the header begins with the address of the section.
        None => {
            let header = header?;
            let bytes = elf.bytes(header.offset, header.file_size)?;
            let parsed = gimli::EhFrameHdr::new(bytes, elf.endian)
                .parse(&bases, elf.word_size() as u8)
                .ok()?;
            let Pointer::Direct(address) = parsed.eh_frame_ptr() else {
                return None;
            };
            let segment = elf
                .segments()
                .filter(|s| s.kind == PT_LOAD)
                .find(|s| (s.address..s.address.saturating_add(s.file_size)).contains(&address))?;
            let skipped = address - segment.address;
            let bytes = elf.bytes(
                segment.offset.checked_add(skipped)?,
                segment.file_size - skipped,
            )?;
            (address, bytes)
        }
    };
    let bases = bases.set_eh_frame(address);
    let mut section = EhFrame::new(data, elf.endian);
    section.set_address_size(elf.word_size() as u8);
    let index = index(&section, &bases, budget);
    Some((
        Table {
            data: Data::part_of(elf, data),
            index,
        },
        bases,
    ))
}

/// Walks up a stack.
pub struct Unwinder<'c, 'a> {
    core: &'c Core<'a>,
    modules: &'c [Module<'a>],
    places: &'c Places,
    budget: &'c Budget,
    signature_mask: u64,
    context: UnwindContext<usize>,
}

/// Why a frame has no caller.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum End {
    /// It is the first one of the thread: the address to return to is undefined.
    Outermost,
    /// Nobody can tell.
    Unknown,
}

impl<'c, 'a> Unwinder<'c, 'a> {
    pub fn new(
        core: &'c Core<'a>,
        modules: &'c [Module<'a>],
        places: &'c Places,
        budget: &'c Budget,
    ) -> Self {
        Self {
            core,
            modules,
            places,
            budget,
            signature_mask: core.signature_mask(),
            context: UnwindContext::new(),
        }
    }

    /// With what there is of its file.
    fn module(&self, address: u64) -> Option<(&'c Module<'a>, Elf<'c>)> {
        let module = self
            .modules
            .iter()
            .find(|module| module.contains(address))?;
        Some((module, module.elf(self.places)?))
    }

    pub fn caller(&mut self, frame: &Frame) -> Result<Frame, End> {
        let mut caller = match self.by_tables(frame) {
            Err(End::Unknown) => self.by_frame_pointer(frame).ok_or(End::Unknown)?,
            caller => caller?,
        };
        // A handler returns to the start of its trampoline, not to what is behind a call.
        caller.is_activation |= self.is_trampoline(caller.call());
        Ok(caller)
    }

    fn tables<'m>(&self, module: &'m Module<'a>, elf: Elf<'_>) -> &'m FrameTables {
        module.frames.get_or_init(|| {
            let names = module.names(self.places, self.budget);
            FrameTables::read(&elf, names.debug_elf().as_ref(), self.budget)
        })
    }

    fn is_trampoline(&self, address: u64) -> bool {
        let Some((module, elf)) = self.module(address) else {
            return false;
        };
        let address = address.wrapping_sub(module.bias);
        self.tables(module, elf)
            .find(address)
            .is_some_and(|entry| entry.is_trampoline)
    }

    fn by_tables(&mut self, frame: &Frame) -> Result<Frame, End> {
        let Some((module, elf)) = self.module(frame.call()) else {
            return Err(End::Unknown);
        };
        let address = frame.call().wrapping_sub(module.bias);
        let endian = self.core.elf.endian;
        let word_size = self.core.elf.word_size() as u8;
        let names = module.names(self.places, self.budget);
        let tables = self.tables(module, elf);
        if let Some((table, bases)) = &tables.eh_frame {
            let mut section = EhFrame::new(table.data.bytes(&elf), endian);
            section.set_address_size(word_size);
            section.set_vendor(self.vendor());
            if let Some(entry) = table.index.find(address) {
                return self.by_section(frame, address, module.bias, &section, bases, entry.offset);
            }
        }
        if let Some(table) = &tables.debug_frame {
            let elf = names
                .debug_elf()
                .filter(|_| tables.is_separate)
                .unwrap_or(elf);
            let mut section = DebugFrame::new(table.data.bytes(&elf), endian);
            section.set_address_size(word_size);
            section.set_vendor(self.vendor());
            if let Some(entry) = table.index.find(address) {
                return self.by_section(
                    frame,
                    address,
                    module.bias,
                    &section,
                    &BaseAddresses::default(),
                    entry.offset,
                );
            }
        }
        Err(End::Unknown)
    }

    fn vendor(&self) -> gimli::Vendor {
        if self.core.elf.machine == EM_AARCH64 {
            gimli::Vendor::AArch64
        } else {
            gimli::Vendor::Default
        }
    }

    fn by_section<'s, S>(
        &mut self,
        frame: &Frame,
        address: u64,
        bias: u64,
        section: &S,
        bases: &BaseAddresses,
        offset: usize,
    ) -> Result<Frame, End>
    where
        S: UnwindSection<Slice<'s>>,
    {
        let Ok(fde) = section.fde_from_offset(bases, S::Offset::from(offset), S::cie_from_offset)
        else {
            return Err(End::Unknown);
        };
        // Its instructions may be as many as its bytes.
        if !self.budget.take(fde.entry_len() as u64) {
            return Err(End::Unknown);
        }
        let mut context = std::mem::take(&mut self.context);
        let row = fde.unwind_info_for_address(section, bases, &mut context, address);
        let caller = row
            .map_err(|_e| End::Unknown)
            .and_then(|row| self.by_row(frame, bias, section, &fde, row));
        self.context = context;
        caller
    }

    /// DWARF 5, 6.4.1, with what the ABI says about registers without a rule.
    fn by_row<'s, S>(
        &self,
        frame: &Frame,
        bias: u64,
        section: &S,
        fde: &FrameDescriptionEntry<Slice<'s>>,
        row: &UnwindTableRow<usize>,
    ) -> Result<Frame, End>
    where
        S: UnwindSection<Slice<'s>>,
    {
        let architecture = architecture(self.core.elf.machine);
        let old = &frame.registers;
        let link = fde.cie().return_address_register();
        if row.register(link) == Some(RegisterRule::Undefined) {
            return Err(End::Outermost);
        }
        let evaluate = |expression: &UnwindExpression<usize>, first: Option<u64>| {
            let expression = expression.get(section).ok()?;
            self.evaluate(expression, fde.cie().encoding(), frame, bias, first)
        };
        let cfa = match row.cfa() {
            CfaRule::RegisterAndOffset { register, offset } => {
                self.address(old.get(*register).ok_or(End::Unknown)?, *offset)
            }
            CfaRule::Expression(expression) => evaluate(expression, None).ok_or(End::Unknown)?,
        };
        let mut values = [None; REGISTERS_MAX];
        for (i, value) in values.iter_mut().enumerate() {
            let register = Register(i as u16);
            *value = match row.register(register) {
                None if i == architecture.stack => Some(cfa),
                None if architecture.preserved.contains(&i) => old.get(register),
                None | Some(RegisterRule::Undefined | RegisterRule::Architectural) => None,
                Some(RegisterRule::SameValue) => old.get(register),
                Some(RegisterRule::Offset(offset)) => self.core.word(self.address(cfa, offset)),
                Some(RegisterRule::ValOffset(offset)) => Some(self.address(cfa, offset)),
                Some(RegisterRule::Register(other)) => old.get(other),
                Some(RegisterRule::Expression(expression)) => {
                    evaluate(&expression, Some(cfa)).and_then(|address| self.core.word(address))
                }
                Some(RegisterRule::ValExpression(expression)) => evaluate(&expression, Some(cfa)),
                Some(RegisterRule::Constant(value)) => Some(value),
            };
        }
        let pc = values.get(usize::from(link.0)).copied().flatten();
        let pc = pc.filter(|pc| *pc != 0).ok_or(End::Outermost)?;
        Ok(Frame {
            registers: Registers {
                values,
                pc: pc & !self.signature_mask,
            },
            is_activation: fde.is_signal_trampoline(),
        })
    }

    /// DWARF 5, 6.4.2: `first` is on the stack at the beginning.
    fn evaluate(
        &self,
        expression: gimli::Expression<Slice<'_>>,
        encoding: gimli::Encoding,
        frame: &Frame,
        bias: u64,
        first: Option<u64>,
    ) -> Option<u64> {
        let mut evaluation = expression.evaluation(encoding);
        if let Some(first) = first {
            evaluation.set_initial_value(first);
        }
        let mut result = evaluation.evaluate().ok()?;
        loop {
            result = match result {
                EvaluationResult::Complete => break,
                EvaluationResult::RequiresMemory { address, size, .. } => {
                    let bytes = self.core.memory(address)?.get(..usize::from(size))?;
                    evaluation.resume_with_memory(Value::Generic(self.core.elf.number(bytes)))
                }
                EvaluationResult::RequiresRegister { register, .. } => {
                    evaluation.resume_with_register(Value::Generic(frame.registers.get(register)?))
                }
                EvaluationResult::RequiresRelocatedAddress(address) => {
                    evaluation.resume_with_relocated_address(address.wrapping_add(bias))
                }
                _ => return None,
            }
            .ok()?;
        }
        match evaluation.result().last()?.location {
            Location::Address { address } => Some(address),
            _ => None,
        }
    }

    /// Addresses may have 32 bits.
    fn address(&self, base: u64, offset: i64) -> u64 {
        let address = base.wrapping_add_signed(offset);
        if self.core.elf.is_64 {
            address
        } else {
            address & 0xffff_ffff
        }
    }

    fn by_frame_pointer(&self, frame: &Frame) -> Option<Frame> {
        let architecture = architecture(self.core.elf.machine);
        let registers = &frame.registers;
        let word = self.core.elf.word_size() as u64;
        let pointer = registers.values[architecture.frame]?;
        let stack = pointer.checked_add(2 * word)?;
        // psABI, 3.2.2, and AAPCS64, 6.4.6: the frame pointer of the caller, and behind it the address to return to.
        let record = self.core.word(pointer).zip(self.core.word(pointer + word));
        // A caller is further up, or this was no frame pointer. The outermost frame has 0.
        let is_below = registers.values[architecture.stack].is_some_and(|old| stack <= old);
        // Only there was elfutils seen to look at the next one as well.
        let is_chain =
            self.core.elf.machine != EM_386 || record.is_some_and(|(caller, _)| caller > pointer);
        if pointer != 0 && is_below || !is_chain {
            return None;
        }
        let mut values = [None; REGISTERS_MAX];
        values[architecture.frame] = record.map(|r| r.0);
        values[architecture.stack] = record.map(|_| stack);
        let address = record.map(|r| r.1);
        let pc = match architecture.link {
            Some(link) => {
                values[link] = address;
                registers.values[link]?
            }
            None => address?,
        };
        // It may be 0 here, unlike with a table.
        Some(Frame {
            registers: Registers {
                values,
                pc: pc & !self.signature_mask,
            },
            is_activation: false,
        })
    }
}
