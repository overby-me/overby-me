//! Stack traces of core files, of x86-64, AArch64 and Intel386: which modules were in memory, where the threads were, how
//! they got there, and what the functions are called. And ELF files, as far as their notes matter. Systemd uses elfutils
//! for this, libdw with libdwfl and libelf.
//!
//! elfutils is GPL-2.0-or-later or LGPL-3.0-or-later, so its sources were not read. The formats are those of the System V
//! ABI, of its supplements for the processors, of DWARF 5, of the Linux Standard Base for `.eh_frame`, of the kernel for
//! core files, and of GDB's manual for separate files. The crate `gimli` reads what DWARF has to say. Where there is a
//! choice, such as which of two symbols an address belongs to, when a stack ends, or what a module is called, it is the
//! one that the compiled library 0.195 was seen to make for core files of many programs, and a comment says so.
//!
//! What there is not: other processors, debug information in `.dwo` files, prelinked files, debuginfod, and processes
//! that still run.
//!
//! Whoever makes a core file may want to do harm with it. Nothing in a file is trusted, and the work that it may cause has a
//! limit. But whoever can write to one of the files that are read may cut it off meanwhile, which
//! kills us: this is for a child process.

pub mod core;
pub mod elf;
pub mod file;
mod frame;
pub mod module;
mod name;
mod section;

use core::{Core, Thread};
use elf::Elf;
use file::Places;
pub use frame::Frame;
use frame::{End, Unwinder};
use module::Module;
use section::Budget;

/// A program that has crashed.
pub struct Program<'a> {
    pub core: Core<'a>,
    pub modules: Vec<Module<'a>>,
    places: Places,
    budget: Budget,
}

impl<'a> Program<'a> {
    /// From a core file. The program's own file is found without help only if its path is in there.
    pub fn new(elf: Elf<'a>, executable: Option<&str>, places: Places) -> Self {
        let core = Core::new(elf);
        let modules = module::find(&core, executable, &places);
        Self {
            core,
            modules,
            places,
            budget: Budget::default(),
        }
    }

    pub fn module(&self, address: u64) -> Option<&Module<'a>> {
        self.modules.iter().find(|module| module.contains(address))
    }

    /// The file of a module, or what memory has of it, if that is all of it.
    pub fn elf<'m>(&self, module: &'m Module<'_>) -> Option<Elf<'m>> {
        module.elf(&self.places)
    }

    pub fn build_id<'m>(&self, module: &'m Module<'_>) -> Option<&'m [u8]> {
        module.build_id(&self.places)
    }

    /// The function that an address of a module is in: its name for the linker, or else the one in the source.
    pub fn function(&self, module: &Module<'_>, address: u64) -> Option<String> {
        let names = module.names(&self.places, &self.budget);
        let elf = module.elf_with_names(&self.places);
        names.find(elf, address.wrapping_sub(module.bias), &self.budget)
    }

    /// From the innermost one outwards. There may be no end.
    pub fn frames(&self, thread: &Thread) -> Frames<'_, 'a> {
        Frames {
            unwinder: Unwinder::new(&self.core, &self.modules, &self.places, &self.budget),
            next: Some(Frame {
                registers: thread.registers.clone(),
                is_activation: true,
            }),
            has_failed: false,
        }
    }
}

/// The frames of a thread.
pub struct Frames<'p, 'a> {
    unwinder: Unwinder<'p, 'a>,
    next: Option<Frame>,
    /// Whether nobody knows if there are more.
    pub has_failed: bool,
}

impl Iterator for Frames<'_, '_> {
    type Item = Frame;

    fn next(&mut self) -> Option<Frame> {
        let frame = self.next.take()?;
        match self.unwinder.caller(&frame) {
            Ok(caller) => self.next = Some(caller),
            Err(end) => self.has_failed = end == End::Unknown,
        }
        Some(frame)
    }
}

#[cfg(test)]
#[path = "tests/build.rs"]
mod build;

#[cfg(test)]
#[path = "tests/program.rs"]
mod tests;

#[cfg(test)]
#[path = "tests/fuzz.rs"]
mod fuzz_tests;
