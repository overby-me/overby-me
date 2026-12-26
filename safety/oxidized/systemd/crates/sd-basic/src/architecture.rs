//! `src/basic/architecture.c`: families of processors, by word width and endianness but not by
//! model or ABI.

use std::sync::OnceLock;

crate::string_table! {
    pub enum Architecture {
        Alpha = "alpha",
        Arc = "arc",
        ArcBe = "arc-be",
        Arm = "arm",
        Arm64 = "arm64",
        Arm64Be = "arm64-be",
        ArmBe = "arm-be",
        Cris = "cris",
        Ia64 = "ia64",
        LoongArch64 = "loongarch64",
        M68k = "m68k",
        Mips = "mips",
        Mips64 = "mips64",
        Mips64Le = "mips64-le",
        MipsLe = "mips-le",
        Nios2 = "nios2",
        Parisc = "parisc",
        Parisc64 = "parisc64",
        Ppc = "ppc",
        Ppc64 = "ppc64",
        Ppc64Le = "ppc64-le",
        PpcLe = "ppc-le",
        RiscV32 = "riscv32",
        RiscV64 = "riscv64",
        S390 = "s390",
        S390x = "s390x",
        Sh = "sh",
        Sh64 = "sh64",
        Sparc = "sparc",
        Sparc64 = "sparc64",
        TileGx = "tilegx",
        X86 = "x86",
        X86_64 = "x86-64",
    }
}

macro_rules! native {
    ($($condition:meta => $native:ident, $tuple:literal, $secondary:expr;)*) => {
        $(
            /// The architecture this program is built for.
            #[cfg($condition)]
            pub const NATIVE_ARCHITECTURE: Architecture = Architecture::$native;
            /// Debian's name for it, see https://wiki.debian.org/Multiarch/Tuples.
            #[cfg($condition)]
            pub const LIB_ARCH_TUPLE: &str = $tuple;
            /// The one whose programs usually run here too.
            #[cfg($condition)]
            pub const ARCHITECTURE_SECONDARY: Option<Architecture> = $secondary;
        )*
    };
}

native! {
    target_arch = "x86_64" => X86_64, "x86_64-linux-gnu", Some(Architecture::X86);
    target_arch = "x86" => X86, "i386-linux-gnu", None;
    all(target_arch = "aarch64", target_endian = "little") => Arm64, "aarch64-linux-gnu", Some(Architecture::Arm);
    all(target_arch = "aarch64", target_endian = "big") => Arm64Be, "aarch64_be-linux-gnu", None;
    all(target_arch = "arm", target_endian = "little") => Arm, "arm-linux-gnueabihf", None;
    all(target_arch = "powerpc64", target_endian = "little") =>
        Ppc64Le, "powerpc64le-linux-gnu", Some(Architecture::PpcLe);
    all(target_arch = "powerpc64", target_endian = "big") => Ppc64, "ppc64-linux-gnu", Some(Architecture::Ppc);
    target_arch = "riscv64" => RiscV64, "riscv64-linux-gnu", None;
    target_arch = "s390x" => S390x, "s390x-linux-gnu", Some(Architecture::S390);
    target_arch = "loongarch64" => LoongArch64, "loongarch64-linux-gnu", None;
}

pub const fn native_architecture() -> Architecture {
    NATIVE_ARCHITECTURE
}

fn architecture_from_machine(machine: &str) -> Option<Architecture> {
    Some(match machine {
        "aarch64" => Architecture::Arm64,
        "aarch64_be" => Architecture::Arm64Be,
        "armv8l" | "armv7ml" | "armv7l" | "armv6l" | "armv5tl" | "armv5tel" | "armv5tejl"
        | "armv4tl" | "armv4l" => Architecture::Arm,
        "armv8b" | "armv7mb" | "armv7b" | "armv6b" | "armv5tejb" | "armv5teb" | "armv5tb"
        | "armv4tb" | "armv4b" => Architecture::ArmBe,
        "alpha" => Architecture::Alpha,
        "arc" => Architecture::Arc,
        "arceb" => Architecture::ArcBe,
        "crisv32" => Architecture::Cris,
        "x86_64" => Architecture::X86_64,
        "i686" | "i586" | "i486" | "i386" => Architecture::X86,
        "ia64" => Architecture::Ia64,
        "parisc64" => Architecture::Parisc64,
        "parisc" => Architecture::Parisc,
        "loongarch64" => Architecture::LoongArch64,
        "m68k" => Architecture::M68k,
        "mips64" => Architecture::Mips64,
        "mips" => Architecture::Mips,
        "nios2" => Architecture::Nios2,
        "ppc64le" => Architecture::Ppc64Le,
        "ppc64" => Architecture::Ppc64,
        "ppcle" => Architecture::PpcLe,
        "ppc" => Architecture::Ppc,
        "riscv64" => Architecture::RiscV64,
        "riscv32" => Architecture::RiscV32,
        "s390x" => Architecture::S390x,
        "s390" => Architecture::S390,
        "sh5" => Architecture::Sh64,
        "sh4a" | "sh4" | "sh3" | "sh2a" | "sh2" => Architecture::Sh,
        "sparc64" => Architecture::Sparc64,
        "sparc" => Architecture::Sparc,
        "tilegx" => Architecture::TileGx,
        "riscv" if cfg!(target_pointer_width = "32") => Architecture::RiscV32,
        "riscv" => Architecture::RiscV64,
        _ => return None,
    })
}

/// The architecture the kernel presents to us, which the user may change with personality().
pub fn uname_architecture() -> Architecture {
    static CACHED: OnceLock<Architecture> = OnceLock::new();
    *CACHED.get_or_init(|| {
        nix::sys::utsname::uname()
            .ok()
            .and_then(|u| architecture_from_machine(u.machine().to_str()?))
            .unwrap_or(NATIVE_ARCHITECTURE)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn this_machine() {
        // Of a native and a secondary architecture the kernel tells which one is asked for.
        let a = uname_architecture();
        assert!(a == native_architecture() || Some(a) == ARCHITECTURE_SECONDARY);
        assert_eq!(architecture_from_machine("i686"), Some(Architecture::X86));
        assert_eq!(
            architecture_from_machine("aarch64"),
            Some(Architecture::Arm64)
        );
        assert_eq!(architecture_from_machine("vax"), None);
    }

    #[test]
    fn names_sort_like_their_variants() {
        assert_eq!(
            Architecture::from_string("x86-64"),
            Some(Architecture::X86_64)
        );
        assert_eq!(
            Architecture::from_string("ppc64-le"),
            Some(Architecture::Ppc64Le)
        );
        assert_eq!(Architecture::COUNT, 33);
    }
}
