//! System calls and their numbers on all architectures, as libseccomp would know them.
//!
//! `syscall_list.txt` is generated from upstream's `syscalls-*.txt`, with what libseccomp 2.6 knows
//! beyond that: the numbers for x32, system calls the kernel dropped, and the negative numbers that
//! stand for system calls an architecture does not have.

macro_rules! architectures {
    ($($name:ident = $token:literal,)*) => {
        $(pub const $name: u32 = $token;)*
        /// In the order of the columns of the table.
        const ARCHITECTURES: &[u32] = &[$($name),*];
    };
}

// The audit architectures, except that x32 has a token of its own.
architectures! {
    SCMP_ARCH_X86_64 = 0xc000_003e,
    SCMP_ARCH_X86 = 0x4000_0003,
    SCMP_ARCH_X32 = 0x4000_003e,
    SCMP_ARCH_ARM = 0x4000_0028,
    SCMP_ARCH_AARCH64 = 0xc000_00b7,
    SCMP_ARCH_LOONGARCH64 = 0xc000_0102,
    SCMP_ARCH_MIPS = 0x0000_0008,
    SCMP_ARCH_MIPS64 = 0x8000_0008,
    SCMP_ARCH_MIPS64N32 = 0xa000_0008,
    SCMP_ARCH_MIPSEL = 0x4000_0008,
    SCMP_ARCH_MIPSEL64 = 0xc000_0008,
    SCMP_ARCH_MIPSEL64N32 = 0xe000_0008,
    SCMP_ARCH_PARISC = 0x0000_000f,
    SCMP_ARCH_PARISC64 = 0x8000_000f,
    SCMP_ARCH_PPC = 0x0000_0014,
    SCMP_ARCH_PPC64 = 0x8000_0015,
    SCMP_ARCH_PPC64LE = 0xc000_0015,
    SCMP_ARCH_RISCV64 = 0xc000_00f3,
    SCMP_ARCH_S390 = 0x0000_0016,
    SCMP_ARCH_S390X = 0x8000_0016,
}

/// Stands for [`NATIVE_ARCH`].
pub const SCMP_ARCH_NATIVE: u32 = 0;

/// The architecture we are compiled for.
pub const NATIVE_ARCH: u32 = if cfg!(all(target_arch = "x86_64", target_pointer_width = "64")) {
    SCMP_ARCH_X86_64
} else if cfg!(target_arch = "x86_64") {
    SCMP_ARCH_X32
} else if cfg!(target_arch = "x86") {
    SCMP_ARCH_X86
} else if cfg!(target_arch = "aarch64") {
    SCMP_ARCH_AARCH64
} else if cfg!(target_arch = "arm") {
    SCMP_ARCH_ARM
} else if cfg!(target_arch = "loongarch64") {
    SCMP_ARCH_LOONGARCH64
} else if cfg!(target_arch = "riscv64") {
    SCMP_ARCH_RISCV64
} else if cfg!(all(target_arch = "powerpc64", target_endian = "little")) {
    SCMP_ARCH_PPC64LE
} else if cfg!(target_arch = "powerpc64") {
    SCMP_ARCH_PPC64
} else if cfg!(target_arch = "powerpc") {
    SCMP_ARCH_PPC
} else if cfg!(target_arch = "s390x") {
    SCMP_ARCH_S390X
} else if cfg!(all(target_arch = "mips64", target_endian = "little")) {
    SCMP_ARCH_MIPSEL64
} else if cfg!(target_arch = "mips64") {
    SCMP_ARCH_MIPS64
} else if cfg!(all(target_arch = "mips", target_endian = "little")) {
    SCMP_ARCH_MIPSEL
} else if cfg!(target_arch = "mips") {
    SCMP_ARCH_MIPS
} else {
    panic!("the numbers of system calls are not known for this architecture")
};

const TEXT: &str = include_str!("syscall_list.txt");

/// Without pointers, which every process would have to relocate.
#[derive(Clone, Copy)]
struct Row {
    /// Where the name is in the text.
    start: u16,
    length: u8,
    /// The negative number for architectures that do not have it, 0 if they all do.
    pseudo: i32,
    /// By architecture, -1 if there is none.
    numbers: [i32; ARCHITECTURES.len()],
}

impl Row {
    fn name(&self) -> &'static str {
        let start = usize::from(self.start);
        TEXT.get(start..start + usize::from(self.length))
            .unwrap_or_default()
    }
}

/// Sorted by name. It has fchroot, which libseccomp 2.6.2 lacks: the sets name it and the kernel has it.
static ROWS: [Row; n_rows()] = parse();

/// The first line has the names of the columns.
const fn n_rows() -> usize {
    let text = TEXT.as_bytes();
    let (mut i, mut lines) = (0, 0);
    while i < text.len() {
        lines += (text[i] == b'\n') as usize;
        i += 1;
    }
    lines - 1
}

const fn parse() -> [Row; n_rows()] {
    let text = TEXT.as_bytes();
    assert!(text.len() <= u16::MAX as usize, "the places fit");
    let mut rows = [Row {
        start: 0,
        length: 0,
        pseudo: 0,
        numbers: [-1; _],
    }; _];
    let mut i = 0;
    while text[i] != b'\n' {
        i += 1;
    }
    let mut row = 0;
    while row < rows.len() {
        i += 1;
        let start = i;
        while text[i] != b' ' {
            i += 1;
        }
        rows[row].start = start as u16;
        rows[row].length = (i - start) as u8;
        let mut column = 0;
        while text[i] != b'\n' {
            i += 1;
            let negative = text[i] == b'-';
            i += negative as usize;
            let digits = i;
            let mut n = 0;
            while text[i].is_ascii_digit() {
                n = 10 * n + (text[i] - b'0') as i32;
                i += 1;
            }
            if column == 0 {
                rows[row].pseudo = if negative { -n } else { n };
            } else if i > digits {
                rows[row].numbers[column - 1] = n;
            }
            column += 1;
        }
        row += 1;
    }
    rows
}

fn row_by_name(name: &str) -> Option<&'static Row> {
    let i = ROWS.binary_search_by(|r| r.name().cmp(name)).ok()?;
    ROWS.get(i)
}

fn column(arch: u32) -> Option<usize> {
    let arch = if arch == SCMP_ARCH_NATIVE {
        NATIVE_ARCH
    } else {
        arch
    };
    ARCHITECTURES.iter().position(|a| *a == arch)
}

/// Whether socket and System V IPC calls can also be made through `socketcall()` and `ipc()`.
pub(crate) fn is_multiplexed(arch: u32) -> bool {
    matches!(
        arch,
        SCMP_ARCH_X86
            | SCMP_ARCH_S390
            | SCMP_ARCH_S390X
            | SCMP_ARCH_MIPS
            | SCMP_ARCH_MIPSEL
            | SCMP_ARCH_PPC
            | SCMP_ARCH_PPC64
            | SCMP_ARCH_PPC64LE
    )
}

/// The first argument of `socketcall()` is 100 less than the negated pseudo number, and that of
/// `ipc()` 200 less.
pub(crate) fn is_multiplexable(pseudo: i32) -> bool {
    matches!(pseudo, -120..=-101 | -224..=-201)
}

/// The real number, unlike with [`seccomp_syscall_resolve_name_arch`].
pub(crate) fn syscall_number(arch: u32, name: &str) -> Option<u32> {
    u32::try_from(row_by_name(name)?.numbers[column(arch)?]).ok()
}

/// The number of a system call on an architecture. It is negative if the architecture does not have
/// that system call, or if there is more than one way to make it.
pub fn seccomp_syscall_resolve_name_arch(arch: u32, name: &str) -> Option<i32> {
    let row = row_by_name(name)?;
    let arch = if arch == SCMP_ARCH_NATIVE {
        NATIVE_ARCH
    } else {
        arch
    };
    let nr = row.numbers[column(arch)?];
    if nr >= 0 && !(is_multiplexed(arch) && is_multiplexable(row.pseudo)) {
        Some(nr)
    } else {
        Some(row.pseudo).filter(|p| *p != 0)
    }
}

/// For the architecture we run on. This is what system call filters store. `None` for names that
/// are not known at all.
pub fn seccomp_syscall_resolve_name(name: &str) -> Option<i32> {
    seccomp_syscall_resolve_name_arch(SCMP_ARCH_NATIVE, name)
}

/// The reverse of [`seccomp_syscall_resolve_name_arch`].
pub fn seccomp_syscall_resolve_num_arch(arch: u32, nr: i32) -> Option<&'static str> {
    let row = if nr < 0 {
        // libseccomp gave switch_endian and sys_debug_setcontext the same one, by mistake, and takes it for the latter. Only
        // filters for other architectures would tell.
        ROWS.iter().rfind(|r| r.pseudo == nr)
    } else {
        let column = column(arch)?;
        ROWS.iter().find(|r| r.numbers[column] == nr)
    };
    row.map(Row::name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_match_those_of_libc() {
        let resolve = |n| seccomp_syscall_resolve_name(n).map(i64::from);
        assert_eq!(resolve("read"), Some(libc::SYS_read));
        assert_eq!(resolve("execve"), Some(libc::SYS_execve));
        assert_eq!(resolve("clone3"), Some(libc::SYS_clone3));
        assert_eq!(resolve("mseal"), Some(libc::SYS_mseal));
        assert_eq!(resolve("not_a_system_call"), None);
        assert_eq!(
            seccomp_syscall_resolve_num_arch(SCMP_ARCH_NATIVE, libc::SYS_read as i32),
            Some("read")
        );
    }

    #[test]
    fn the_table_is_that_of_the_text() {
        assert_eq!(TEXT.lines().skip(1).count(), ROWS.len());
        for (line, row) in TEXT.lines().skip(1).zip(&ROWS) {
            let mut words = line.split(' ');
            assert_eq!(words.next(), Some(row.name()));
            let mut number = |none| words.next().map(|w| w.parse().unwrap_or(none));
            assert_eq!(number(0), Some(row.pseudo), "{line}");
            assert!(row.numbers.iter().all(|n| number(-1) == Some(*n)), "{line}");
            assert_eq!(number(0), None);
        }
        assert!(ROWS.is_sorted_by(|a, b| a.name() < b.name()));
    }

    #[test]
    fn every_number_resolves_to_its_name() {
        for row in &ROWS {
            for arch in ARCHITECTURES {
                if let Some(nr) = seccomp_syscall_resolve_name_arch(*arch, row.name()) {
                    let name = seccomp_syscall_resolve_num_arch(*arch, nr).unwrap();
                    // On arm sync_file_range2() goes by two names, and libseccomp has one pseudo
                    // number for two system calls of ppc.
                    let expected = match row.name() {
                        "sync_file_range2" if nr >= 0 && *arch == SCMP_ARCH_ARM => {
                            "arm_sync_file_range"
                        }
                        "switch_endian" if nr < 0 => "sys_debug_setcontext",
                        name => name,
                    };
                    assert_eq!(name, expected);
                }
            }
        }
    }

    #[test]
    fn missing_and_multiplexed_calls_have_pseudo_numbers() {
        let resolve = seccomp_syscall_resolve_name_arch;
        assert!(resolve(SCMP_ARCH_X86_64, "mmap2").unwrap() < 0);
        assert_eq!(resolve(SCMP_ARCH_X86, "mmap2"), Some(192));
        assert_eq!(resolve(SCMP_ARCH_X86, "socket"), Some(-101));
        assert_eq!(syscall_number(SCMP_ARCH_X86, "socket"), Some(359));
        assert_eq!(syscall_number(SCMP_ARCH_X86, "accept"), None);
        assert_eq!(resolve(SCMP_ARCH_MIPSEL, "accept"), Some(-105));
        assert_eq!(syscall_number(SCMP_ARCH_MIPSEL, "accept"), Some(4168));
        assert_eq!(resolve(SCMP_ARCH_MIPSEL64, "accept"), Some(5042));
        // Only processors with 32 bits have two kinds of time.
        assert_eq!(resolve(SCMP_ARCH_PARISC, "futex_time64"), Some(422));
        assert!(resolve(SCMP_ARCH_PARISC64, "futex_time64").unwrap() < 0);
        assert_eq!(resolve(SCMP_ARCH_X32, "execve"), Some(0x4000_0000 + 520));
        assert_eq!(resolve(SCMP_ARCH_AARCH64, "openat"), Some(56));
    }
}
