//! BPF without libbpf: system calls (`bpf-program.c`, `bpf-link.c`), the type information of the kernel (`bpf-util.c`), and
//! an assembler for the programs that upstream compiles from C.

pub mod bpf_asm;
pub mod bpf_link;
pub mod bpf_program;
pub mod bpf_ringbuf;
pub mod bpf_util;
