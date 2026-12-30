//! `src/shared/bpf-util.c`, and what libbpf does for upstream: the type information of the running
//! kernel (BTF), for the offsets of members and the numbers of functions.

use std::os::fd::{AsRawFd, BorrowedFd, OwnedFd};

use sd_basic::errno::errno_of;
use sd_basic::{Errno, Result, log_debug, log_debug_errno};

use crate::bpf_program::{BPF_TOKEN_CREATE, bpf_fd};

const BTF_MAGIC: u16 = 0xeb9f;
const BTF_TYPE_SIZE: usize = 12;

// `enum BTF_KIND_*`
const BTF_KIND_STRUCT: u32 = 4;
const BTF_KIND_UNION: u32 = 5;
const BTF_KIND_ENUM: u32 = 6;
const BTF_KIND_FUNC: u32 = 12;

/// What follows a type of each kind: a fixed part, and one per element, in bytes. Newer kernels bring
/// a table of their own that includes the kinds we do not know.
const KIND_LAYOUT: [(u8, u8); 20] = [
    (0, 0),
    (4, 0),  // int
    (0, 0),  // pointer
    (12, 0), // array
    (0, 12), // struct
    (0, 12), // union
    (0, 8),  // enum
    (0, 0),  // forward declaration
    (0, 0),  // typedef
    (0, 0),  // volatile
    (0, 0),  // const
    (0, 0),  // restrict
    (0, 0),  // function
    (0, 8),  // prototype
    (4, 0),  // variable
    (0, 12), // section
    (0, 0),  // float
    (4, 0),  // declaration tag
    (0, 0),  // type tag
    (0, 12), // 64 bit enum
];

/// `struct btf_type`
#[derive(Clone, Copy)]
struct Type {
    name_off: usize,
    kind: u32,
    /// The number of elements.
    vlen: usize,
    kind_flag: bool,
    /// Of what follows the type.
    data: usize,
}

#[derive(Default)]
pub struct Btf {
    /// All that comes before the strings, of the kernel and then of the module.
    data: Vec<u8>,
    strings: Vec<u8>,
    /// By number, which starts with 1.
    types: Vec<Type>,
}

impl Btf {
    pub fn load_vmlinux() -> Result<Self> {
        Self::parse(&std::fs::read("/sys/kernel/btf/vmlinux").map_err(|e| errno_of(&e))?)
    }

    /// Adds the types of a module, which continue the numbers and the strings of the kernel. So there can only be one.
    pub fn add_module(&mut self, name: &str) -> Result {
        self.append(&std::fs::read(format!("/sys/kernel/btf/{name}")).map_err(|e| errno_of(&e))?)
    }

    fn u32_at(data: &[u8], at: usize) -> Result<u32> {
        let b = at
            .checked_add(4)
            .and_then(|end| data.get(at..end))
            .ok_or(Errno::EINVAL)?;
        Ok(u32::from_ne_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn parse(data: &[u8]) -> Result<Self> {
        let mut btf = Self::default();
        btf.append(data)?;
        Ok(btf)
    }

    fn append(&mut self, data: &[u8]) -> Result {
        if data.get(..2) != Some(&BTF_MAGIC.to_ne_bytes()) {
            return Err(Errno::EINVAL);
        }
        let header = |at| Self::u32_at(data, at).map(|v| v as usize);
        let header_len = header(4)?;
        let (types_start, types_len) = (header_len + header(8)?, header(12)?);
        let strings_start = header_len + header(16)?;
        let strings = data
            .get(strings_start..strings_start + header(20)?)
            .ok_or(Errno::EINVAL)?;
        let layout = if header_len >= 32 && header(28)? > 0 {
            let start = header_len + header(24)?;
            let table = data.get(start..start + header(28)?).ok_or(Errno::EINVAL)?;
            table
                .as_chunks::<4>()
                .0
                .iter()
                .map(|l| (l[0], l[1]))
                .collect()
        } else {
            KIND_LAYOUT.to_vec()
        };

        let mut types = Vec::new();
        let mut at = types_start;
        while at < types_start + types_len {
            let info = Self::u32_at(data, at + 4)?;
            // Bits that older kernels do not use are 0 there.
            let (kind, vlen) = (info >> 24 & 0x7f, (info & 0xff_ffff) as usize);
            let (fixed, element) = layout.get(kind as usize).copied().ok_or(Errno::EINVAL)?;
            types.push(Type {
                name_off: Self::u32_at(data, at)? as usize,
                kind,
                vlen,
                kind_flag: info >> 31 != 0,
                data: self.data.len() + at + BTF_TYPE_SIZE,
            });
            at += BTF_TYPE_SIZE + usize::from(fixed) + vlen * usize::from(element);
        }
        self.data.extend_from_slice(&data[..strings_start]);
        self.strings.extend_from_slice(strings);
        self.types.extend(types);
        Ok(())
    }

    fn has_name(&self, name_off: usize, name: &str) -> bool {
        self.strings
            .get(name_off..)
            .and_then(|s| s.strip_prefix(name.as_bytes()))
            .is_some_and(|rest| rest.first() == Some(&0))
    }

    fn all(&self, name: &str, kind: u32) -> impl Iterator<Item = (u32, Type)> {
        let numbered = (1..).zip(self.types.iter().copied());
        numbered.filter(move |(_, t)| t.kind == kind && self.has_name(t.name_off, name))
    }

    pub fn function(&self, name: &str) -> Result<u32> {
        self.all(name, BTF_KIND_FUNC)
            .next()
            .map(|(id, _)| id)
            .ok_or(Errno::ESRCH)
    }

    pub fn structure(&self, name: &str) -> Result<u32> {
        self.all(name, BTF_KIND_STRUCT)
            .next()
            .map(|(id, _)| id)
            .ok_or(Errno::ESRCH)
    }

    /// The offset in bits, looking into members without a name as well.
    fn find_member(&self, t: &Type, name: &str) -> Option<u32> {
        (0..t.vlen).find_map(|i| {
            let at = t.data + 12 * i;
            let name_off = Self::u32_at(&self.data, at).ok()? as usize;
            let offset = Self::u32_at(&self.data, at + 8).ok()?;
            // The upper bits are the size of a bit field then.
            let offset = if t.kind_flag {
                offset & 0xff_ffff
            } else {
                offset
            };
            if name_off != 0 {
                return self.has_name(name_off, name).then_some(offset);
            }
            let id = Self::u32_at(&self.data, at + 4).ok()?;
            let inner = self.types.get((id as usize).checked_sub(1)?)?;
            if !matches!(inner.kind, BTF_KIND_STRUCT | BTF_KIND_UNION) {
                return None;
            }
            self.find_member(inner, name).map(|o| o + offset)
        })
    }

    /// The offset of a member in bytes.
    pub fn member(&self, structure: &str, name: &str) -> Result<u32> {
        let found = self
            .all(structure, BTF_KIND_STRUCT)
            .chain(self.all(structure, BTF_KIND_UNION))
            .find_map(|(_, t)| self.find_member(&t, name));
        match found {
            Some(bits) if bits % 8 == 0 => Ok(bits / 8),
            _ => {
                log_debug!("Kernel BTF has no usable member {name} in {structure}.");
                Err(Errno::ESRCH)
            }
        }
    }

    pub fn enumerator(&self, enumeration: &str, name: &str) -> Result<i32> {
        self.all(enumeration, BTF_KIND_ENUM)
            .flat_map(|(_, t)| (0..t.vlen).map(move |i| t.data + 8 * i))
            .find(|at| {
                Self::u32_at(&self.data, *at).is_ok_and(|off| self.has_name(off as usize, name))
            })
            .and_then(|at| Self::u32_at(&self.data, at + 4).ok())
            .map(|v| v as i32)
            .ok_or(Errno::ESRCH)
    }
}

/// For `BPF_TOKEN_CREATE`
#[repr(C)]
struct AttrTokenCreate {
    flags: u32,
    bpffs_fd: u32,
}

/// A token stands for what the BPF file system was mounted with: the commands, maps and programs that
/// its user namespace may use. `ENOENT` if that is nothing.
pub fn bpf_token_create(bpffs_fd: BorrowedFd<'_>) -> Result<OwnedFd> {
    let mut attr = AttrTokenCreate {
        flags: 0,
        bpffs_fd: bpffs_fd.as_raw_fd() as u32,
    };
    // SAFETY: the structure for this command, without addresses.
    unsafe { bpf_fd(BPF_TOKEN_CREATE, &mut attr) }
}

/// Whether the kernel has the function. That does not mean that programs may call it.
pub fn bpf_kernel_has_kfunc(name: &str) -> bool {
    match Btf::load_vmlinux() {
        Ok(btf) => {
            let has = btf.function(name).is_ok();
            log_debug!(
                "Kernel BTF {} {name}().",
                if has { "provides" } else { "lacks" }
            );
            has
        }
        Err(e) => {
            log_debug_errno!(
                e,
                "Failed to load vmlinux BTF, assuming kfunc {name}() is unavailable"
            );
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `struct a { int x; union { struct { int y; int z:3; }; }; }`, `enum e { V = 7 }`, `f()`
    fn sample(with_layout: bool) -> Vec<u8> {
        let strings = b"\0a\0x\0y\0z\0e\0V\0f\0int\0";
        let name = |s: &str| {
            let needle = [b"\0", s.as_bytes(), b"\0"].concat();
            strings
                .windows(needle.len())
                .position(|w| w == needle)
                .unwrap() as u32
                + 1
        };
        let info = |kind: u32, vlen: u32, flag: u32| kind << 24 | vlen | flag << 31;
        let mut types: Vec<u32> = Vec::new();
        types.extend([name("int"), info(1, 0, 0), 4, 0x0100_0020]); // 1
        types.extend([
            0,
            info(4, 2, 1),
            8,
            name("y"),
            1,
            0,
            name("z"),
            1,
            3 << 24 | 35,
        ]); // 2
        types.extend([0, info(5, 1, 0), 8, 0, 2, 0]); // 3
        types.extend([name("a"), info(4, 2, 0), 16, name("x"), 1, 0, 0, 3, 64]); // 4
        types.extend([name("e"), info(6, 1, 0), 4, name("V"), 7]); // 5
        if with_layout {
            types.extend([0, info(20, 2, 0), 0, 1, 2, 3]); // 6, one that we do not know
        }
        types.extend([name("f"), info(12, 0, 0), 0]);

        let mut layout: Vec<u8> = KIND_LAYOUT
            .iter()
            .flat_map(|(a, b)| [*a, *b, 0, 0])
            .collect();
        layout.extend([4, 4, 0, 0]);
        let types: Vec<u8> = types.into_iter().flat_map(u32::to_ne_bytes).collect();
        let header_len = if with_layout { 32 } else { 24 };
        let mut data = BTF_MAGIC.to_ne_bytes().to_vec();
        data.extend([1, 0]);
        let mut fields = vec![header_len, 0, types.len(), types.len(), strings.len()];
        if with_layout {
            fields.extend([types.len() + strings.len(), layout.len()]);
        }
        data.extend(fields.into_iter().flat_map(|v| (v as u32).to_ne_bytes()));
        data.extend(types);
        data.extend(strings);
        if with_layout {
            data.extend(layout);
        }
        data
    }

    #[test]
    fn members_are_found_in_unnamed_ones() {
        for (with_layout, f) in [(false, 6), (true, 7)] {
            let btf = Btf::parse(&sample(with_layout)).unwrap();
            assert_eq!((btf.member("a", "x"), btf.member("a", "y")), (Ok(0), Ok(8)));
            // A bit field that does not start with a byte.
            assert_eq!(btf.member("a", "z"), Err(Errno::ESRCH));
            assert_eq!(btf.member("b", "x"), Err(Errno::ESRCH));
            assert_eq!(
                (btf.enumerator("e", "V"), btf.function("f")),
                (Ok(7), Ok(f))
            );
            assert_eq!(btf.function("a"), Err(Errno::ESRCH));
        }
    }

    #[test]
    fn garbage_is_refused() {
        assert!(Btf::parse(&[]).is_err());
        let data = sample(false);
        assert!(Btf::parse(&data[..40]).is_err());
        // A kind that cannot be skipped without knowing its size.
        let mut unknown = sample(false);
        unknown[24 + 4..24 + 8].copy_from_slice(&(25u32 << 24).to_ne_bytes());
        assert!(Btf::parse(&unknown).is_err());
    }

    #[test]
    fn this_kernel() {
        let Ok(btf) = Btf::load_vmlinux() else { return };
        for (structure, member) in [
            ("file", "f_inode"),
            ("inode", "i_sb"),
            ("super_block", "s_magic"),
            ("super_block", "s_dev"),
            ("vm_area_struct", "vm_flags"),
            ("task_struct", "tgid"),
        ] {
            assert!(
                btf.member(structure, member).is_ok(),
                "{structure}.{member}"
            );
        }
        assert_eq!(btf.member("bpf_attr", "link_id"), Ok(0));
        assert!(btf.function("schedule").is_ok());
    }
}
