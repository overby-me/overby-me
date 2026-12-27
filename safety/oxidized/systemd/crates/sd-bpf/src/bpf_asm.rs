//! An assembler for the programs that upstream writes in C, in `src/bpf`: instructions with labels
//! to jump to, and what the compiler makes of `BPF_CORE_READ()`.

use std::os::fd::{AsRawFd, BorrowedFd};

use crate::bpf_program::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Label(usize);

#[derive(Default)]
pub struct Assembler {
    insns: Vec<BpfInsn>,
    /// Where the labels are, once that is known.
    labels: Vec<Option<usize>>,
    /// Jumps whose distance has to be filled in.
    jumps: Vec<(usize, Label)>,
}

impl Assembler {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn label(&mut self) -> Label {
        self.labels.push(None);
        Label(self.labels.len() - 1)
    }

    /// The label is here.
    ///
    /// # Panics
    ///
    /// If it is somewhere else already.
    pub fn bind(&mut self, label: Label) {
        let old = self.labels[label.0].replace(self.insns.len());
        assert!(old.is_none(), "label bound twice");
    }

    pub fn emit(&mut self, insns: &[BpfInsn]) {
        self.insns.extend_from_slice(insns);
    }

    pub fn jump(&mut self, to: Label) {
        self.jump_insn(BpfInsn::jmp_a(0), to);
    }

    /// Compares all 64 bits with the sign-extended value.
    pub fn jump_if(&mut self, op: u8, reg: u8, imm: i32, to: Label) {
        self.jump_insn(BpfInsn::jmp_imm(op, reg, imm, 0), to);
    }

    pub fn jump32_if(&mut self, op: u8, reg: u8, imm: i32, to: Label) {
        self.jump_insn(BpfInsn::jmp32_imm(op, reg, imm, 0), to);
    }

    pub fn jump_if_reg(&mut self, op: u8, a: u8, b: u8, to: Label) {
        self.jump_insn(BpfInsn::jmp_reg(op, a, b, 0), to);
    }

    fn jump_insn(&mut self, insn: BpfInsn, to: Label) {
        self.jumps.push((self.insns.len(), to));
        self.insns.push(insn);
    }

    /// The address of a variable on the stack, relative to the frame pointer.
    pub fn stack_address(&mut self, reg: u8, slot: i16) {
        self.emit(&[
            BpfInsn::mov64_reg(reg, BPF_REG_10),
            BpfInsn::alu64_imm(BPF_ADD, reg, i32::from(slot)),
        ]);
    }

    pub fn load_map(&mut self, reg: u8, map: BorrowedFd<'_>) {
        self.emit(&BpfInsn::ld_map_fd(reg, map.as_raw_fd()));
    }

    /// The address inside of the only element of an array map, as for global variables.
    pub fn load_map_value(&mut self, reg: u8, map: BorrowedFd<'_>, offset: u32) {
        self.emit(&BpfInsn::ld_imm64_raw(
            reg,
            BPF_PSEUDO_MAP_VALUE,
            map.as_raw_fd(),
            offset as i32,
        ));
    }

    /// `r0 = bpf_map_lookup_elem(map, &slot)`
    pub fn map_lookup(&mut self, map: BorrowedFd<'_>, slot: i16) {
        self.stack_address(BPF_REG_2, slot);
        self.load_map(BPF_REG_1, map);
        self.emit(&[BpfInsn::call(BPF_FUNC_MAP_LOOKUP_ELEM)]);
    }

    /// `BPF_CORE_READ_INTO(&dst, src, ...)`: follows pointers through the members at `offsets`, and
    /// stores the last one, of which `size` bytes are read, on the stack. `tmp` is a slot of 8 bytes
    /// for the pointers on the way. Changes r0 to r5. Whatever cannot be read is 0.
    pub fn core_read(&mut self, src: u8, offsets: &[u32], size: i32, tmp: i16, dst: i16) {
        for (i, offset) in offsets.iter().enumerate() {
            let is_last = i + 1 == offsets.len();
            self.emit(&[
                if i == 0 {
                    BpfInsn::mov64_reg(BPF_REG_3, src)
                } else {
                    BpfInsn::ldx_mem(BPF_DW, BPF_REG_3, BPF_REG_10, tmp)
                },
                BpfInsn::alu64_imm(BPF_ADD, BPF_REG_3, *offset as i32),
            ]);
            self.stack_address(BPF_REG_1, if is_last { dst } else { tmp });
            self.emit(&[
                BpfInsn::mov32_imm(BPF_REG_2, if is_last { size } else { 8 }),
                BpfInsn::call(BPF_FUNC_PROBE_READ_KERNEL),
            ]);
        }
    }

    pub fn return_imm(&mut self, value: i32) {
        self.emit(&[BpfInsn::mov64_imm(BPF_REG_0, value), BpfInsn::exit()]);
    }

    /// # Panics
    ///
    /// If there is a jump to a label that was never bound, or too far away.
    #[expect(
        clippy::expect_used,
        reason = "a mistake in one of our own programs, for which a compiler would fail"
    )]
    pub fn finish(mut self) -> Vec<BpfInsn> {
        for (at, label) in self.jumps {
            let target = self.labels[label.0].expect("jump to nowhere");
            self.insns[at].off =
                i16::try_from(target as i64 - at as i64 - 1).expect("jump too far");
        }
        self.insns
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jumps_are_relative_to_the_next_instruction() {
        let mut a = Assembler::new();
        let (again, out) = (a.label(), a.label());
        a.bind(again);
        a.jump_if(BPF_JEQ, BPF_REG_1, 0, out);
        a.emit(&[BpfInsn::alu64_imm(BPF_ADD, BPF_REG_1, -1)]);
        a.jump(again);
        a.bind(out);
        a.return_imm(0);
        let insns = a.finish();
        assert_eq!((insns[0].off, insns[2].off, insns.len()), (2, -3, 5));
    }

    #[test]
    #[should_panic(expected = "jump to nowhere")]
    fn labels_have_to_be_bound() {
        let mut a = Assembler::new();
        let l = a.label();
        a.jump(l);
        a.finish();
    }

    #[test]
    fn chains_go_through_the_temporary_slot() {
        let mut a = Assembler::new();
        a.core_read(BPF_REG_6, &[0x20, 0x28, 0x10], 4, -16, -4);
        let insns = a.finish();
        assert_eq!(insns.len(), 3 * 6);
        assert_eq!(insns[0], BpfInsn::mov64_reg(BPF_REG_3, BPF_REG_6));
        assert_eq!(
            insns[6],
            BpfInsn::ldx_mem(BPF_DW, BPF_REG_3, BPF_REG_10, -16)
        );
        assert_eq!(insns[13], BpfInsn::alu64_imm(BPF_ADD, BPF_REG_3, 0x10));
        assert_eq!(insns[15], BpfInsn::alu64_imm(BPF_ADD, BPF_REG_1, -4));
        assert_eq!(insns[16], BpfInsn::mov32_imm(BPF_REG_2, 4));
    }
}
