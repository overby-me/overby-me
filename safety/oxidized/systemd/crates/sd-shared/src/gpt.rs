//! `src/shared/gpt.c`: the partition types of the Discoverable Partitions
//! Specification.

use std::sync::LazyLock;

use sd_basic::Result;
use sd_basic::architecture::Architecture::{self, *};
use sd_basic::architecture::{ARCHITECTURE_SECONDARY, native_architecture};
pub use sd_basic::gpt::*;
use sd_basic::id128::{Id128, sd_id128_from_string};
use sd_basic::utf8::utf8_to_utf16;

use PartitionDesignator as D;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GptPartitionType {
    pub uuid: Id128,
    pub name: Option<&'static str>,
    pub arch: Option<Architecture>,
    pub designator: Option<PartitionDesignator>,
}

/// The kinds of partitions every architecture has, in the order of ARCH_TYPES.
const ARCH_KINDS: [(&str, &str, PartitionDesignator); 6] = [
    ("root", "", D::Root),
    ("root", "-verity", D::RootVerity),
    ("root", "-verity-sig", D::RootVeritySig),
    ("usr", "", D::Usr),
    ("usr", "-verity", D::UsrVerity),
    ("usr", "-verity-sig", D::UsrVeritySig),
];

/// An architecture, its name in partition types followed by aliases, and the
/// types from sd-gpt.h.
type ArchTypes = (Architecture, &'static [&'static str], [u128; 6]);

const ARCH_TYPES: &[ArchTypes] = &[
    (
        Alpha,
        &["alpha"],
        [
            0x6523f8ae3eb14e2aa05a18b695ae656f,
            0xfc56d9e9e6e54c06be32e74407ce09a5,
            0xd46495b7a053414f80f7700c99921ef8,
            0xe18cf08c33ec4c0d8246c6c6fb3da024,
            0x8cce0d25c0d04a44bd8746331bf1df67,
            0x5c6e1c76076a457aa0fef3b4cd21ce6e,
        ],
    ),
    (
        Arc,
        &["arc"],
        [
            0xd27f46ed29194cb8bd259531f3c16534,
            0x24b2d9750f974521afa1cd531e421b8d,
            0x143a70bacbd34f06919f6c05683a78bc,
            0x7978a68363164922bbee38bff5a2fecc,
            0xfca0598cd88045918c164eda05c7347c,
            0x94f9a9a19971427aa40050cb297f0f35,
        ],
    ),
    (
        Arm,
        &["arm", "armv7l"],
        [
            0x69dad7102ce44e3cb16c21a1d49abed3,
            0x7386cdf2203c47a9a498f2ecce45a2d6,
            0x42b0455feb11491d98d356145ba9d037,
            0x7d0359a302b34f0a865c654403e70625,
            0xc215d7517bcd4649be906627490a4c05,
            0xd7ff812f37d14902a810d76ba57b975a,
        ],
    ),
    (
        Arm64,
        &["arm64", "aarch64"],
        [
            0xb921b0451df041c3af444c6f280d3fae,
            0xdf3300ced69f4c92978c9bfb0f38d820,
            0x6db69de629f44758a7a5962190f00ce3,
            0xb0e01050ee5f4390949a9101b17104e9,
            0x6e11a4e7fbca4dedb9e9e1a512bb664e,
            0xc23ce4ff44bd4b00b2d4b41b3419e02a,
        ],
    ),
    (
        Ia64,
        &["ia64"],
        [
            0x993d8d3df80e4225855a9daf8ed7ea97,
            0x86ed10d5b60745bb8957d350f23d0571,
            0xe98b36ee32ba48829b120ce14655f46a,
            0x4301d2a64e3b4b2abb949e0b2c4225ea,
            0x6a491e033be745458e3883320e0ea880,
            0x8de58bc22a43460db14ea76e4a17b47f,
        ],
    ),
    (
        LoongArch64,
        &["loongarch64", "loong64"],
        [
            0x77055800792c4f94b39a98c91b762bb6,
            0xf3393b22e9af4613a9489d3bfbd0c535,
            0x5afb67ebecc84f85ae8eac1e7c50e7d0,
            0xe611c702575c4cbe9a46434fa0bf7e3f,
            0xf46b2c2659ae48f09106c50ed47f673d,
            0xb024f315d330444c846144bbde524e99,
        ],
    ),
    (
        Mips,
        &["mips"],
        [
            0xe94345446e2c47ccbae212d6deafb44c,
            0x7a430799f7114c7e8e5b1d685bd48607,
            0xbba210a29c5d45ee9e87ff2ccbd002d0,
            0x773b2abc2a9943988bf503baac40d02b,
            0x6e5a1bc8d22349b7bca837a5fcceb996,
            0x97ae158df216497b8057f7f905770f54,
        ],
    ),
    (
        Mips64,
        &["mips64"],
        [
            0xd113af7680ef41b4bdb60cff4d3d4a25,
            0x579536f86a334055a95adf2d5e2c42a8,
            0x43ce94d40f3d49998250b9deafd98e6e,
            0x57e13958733143658e6e35eeee17c61b,
            0x81cf9d9074584df48dcfc8a3a404f09b,
            0x05816ce2dd404ac6a61d37d32dc1ba7d,
        ],
    ),
    (
        MipsLe,
        &["mips-le", "mipsel"],
        [
            0x37c58c8ad9134156a25f48b1b64e07f0,
            0xd7d150d22a044a338f1216651205ff7b,
            0xc919cc1f44564eff918cf75e94525ca5,
            0x0f4868e999524706979f3ed3a473e947,
            0x46b98d8db55c4e8faab337fca7f80752,
            0x3e23ca0ba4bc4b4e80875ab6a26aa8a9,
        ],
    ),
    (
        Mips64Le,
        &["mips64-le", "mips64el"],
        [
            0x700bda437a344507b179eeb93d7a7ca3,
            0x16b417f83e064f578dd29b5232f41aa6,
            0x904e58ef5c654a319c576af5fc7c5de7,
            0xc97c1f32ba0640b49f22236061b08aa8,
            0x3c3d61feb5f3414dbb718739a694a4ef,
            0xf2c2c7eeadcc4351b5c6ee9816b66e16,
        ],
    ),
    (
        Parisc,
        &["parisc", "hppa"],
        [
            0x1aacdb3b54444138bd9ee5c2239b2346,
            0xd212a430fbc549f9a983a7feef2b8d0e,
            0x15de617065d3431c916eb0dcd8393f25,
            0xdc4a448069174262a4ecdb9384949f25,
            0x5843d618ec3748d79f12cea8e08768b2,
            0x450dd7d1322445ec9cf2a43a346d71ee,
        ],
    ),
    (
        Ppc,
        &["ppc"],
        [
            0x1de3f1effa9847b58dcd4a860a654d78,
            0x98cfe649158846dcb2f0add147424925,
            0x1b31b5aaadd9463ab2edbd467fc857e7,
            0x7d14fec5cc71415d9d6c06bf0b3c3eaf,
            0xdf765d00270e49e5bc75f47bb2118b09,
            0x7007891dd3714a8086a45cb875b9302e,
        ],
    ),
    (
        Ppc64,
        &["ppc64"],
        [
            0x912ade1da83949138964a10eee08fbd2,
            0x9225a9a33c194d89b4f6eeff88f17631,
            0xf5e2c20c45b24ffabce92a60737e1aaf,
            0x2c9739e2f06846b39fd001c5a9afbcca,
            0xbdb528a5a259475fa87dda53fa736a07,
            0x0b888863d7f84d9e9766239fce4d58af,
        ],
    ),
    (
        Ppc64Le,
        &["ppc64-le", "ppc64le", "ppc64el"],
        [
            0xc31c45e63f39412e80fb4809c4980599,
            0x906bd94445894aaea4e4dd983917446a,
            0xd4a236e7e8734c07bf1dbf6cf7f1c3c6,
            0x15bb03af77e74d4ab12bc0d084f7491c,
            0xee2b998321e8415386d9b6901a54d1ce,
            0xc8bfbd1e268e45218bbabf314c399557,
        ],
    ),
    (
        RiscV32,
        &["riscv32"],
        [
            0x60d5a7fe8e7d435cb7143dd8162144e1,
            0xae0253be11674007ac6843926c14c5de,
            0x3a112a7587294380b4cf764d79934448,
            0xb933fb225c3f4f91af90e2bb0fa50702,
            0xcb1ee4e38cd04136a0a4aa61a32e8730,
            0xc3836a13313745bab583b16c50fe5eb4,
        ],
    ),
    (
        RiscV64,
        &["riscv64"],
        [
            0x72ec70a6cf7440e6bd494bda08e8f224,
            0xb6ed5582440b4209b8da5ff7c419ea3d,
            0xefe0f087ea8d4469821a4c2a96a8386a,
            0xbeaec34b8442439ba40b984381ed097d,
            0x8f1056be9b0547c481d6be53128e5b54,
            0xd2f9000a7a18453fb5cd4d32f77a7b32,
        ],
    ),
    (
        S390,
        &["s390"],
        [
            0x08a7acea624c4a2091e86e0fa67d23f9,
            0x7ac63b47b25c463b8df8b4a94e6c90e1,
            0x3482388e4254435aa241766a065f9960,
            0xcd0f869bd0fb4ca0b1419ea87cc78d66,
            0xb663c618e7bc4d6d90aa11b756bb1797,
            0x17440e4fa8d0467fa46e3912ae6ef2c5,
        ],
    ),
    (
        S390x,
        &["s390x"],
        [
            0x5eead9a9fe094a1ea1d7520d00531306,
            0xb325bfbec7be4ab88357139e652d2f6b,
            0xc80187a573a3491a901a017c3fa953e9,
            0x8a4f577050aa4ed3874a99b710db6fea,
            0x31741cc41a2a4111a581e00b447d2d06,
            0x3f324816667b46ae86ee9b0c0c6c11b4,
        ],
    ),
    (
        TileGx,
        &["tilegx"],
        [
            0xc50cdd7038624cc390e1809a8c93ee2c,
            0x966061ec28e44b2eb4a51f0a825a1d84,
            0xb367143997b04a5390f72d5a8f3ad47b,
            0x55497029c7c144ccaa39815ed1558630,
            0x2fb4bf5607fa42da81326b139f2026ae,
            0x4ede75e26ccc4cc8b9c770334b087510,
        ],
    ),
    (
        X86,
        &["x86", "i386", "i486", "i586", "i686"],
        [
            0x44479540f29741b29af7d131d5f0458a,
            0xd13c5d3bb5d1422ab29f9454fdc89d76,
            0x5996fc05109c48de808b23fa0830b676,
            0x75250d768cc6458ebd66bd47cc81a812,
            0x8f461b0d14ee4e819aa9049b6fb97abd,
            0x974a71c0de4143c3be5d5c5ccd1ad2c0,
        ],
    ),
    (
        X86_64,
        &["x86-64", "x86_64", "amd64"],
        [
            0x4f68bce3e8cd4db196e7fbcaf984b709,
            0x2c7357edebd246d9aec123d437ec2bf5,
            0x41092b059fc84523994f2def0408b176,
            0x8484680c952148c69c11b0720656f69e,
            0x77ff5f63e7b64633acf41565b864c0e6,
            0xe7bb33fb06cf4e818273e543b413e2e2,
        ],
    ),
];

const OTHER_TYPES: &[(u128, &str, Option<PartitionDesignator>)] = &[
    (0xc12a7328f81f11d2ba4b00a0c93ec93b, "esp", Some(D::Esp)),
    (
        0xbc13c2ff59e64262a352b275fd6f7172,
        "xbootldr",
        Some(D::Xbootldr),
    ),
    (0x0657fd6da4ab43c484e50933c84b4f4f, "swap", Some(D::Swap)),
    (0x933ac7e12eb44f13b8440e14e2aef915, "home", Some(D::Home)),
    (0x3b8f842520e04f3b907f1a25a76f98e8, "srv", Some(D::Srv)),
    (0x4d21b016b53445c2a9fb5c16e091fd2d, "var", Some(D::Var)),
    (0x7ec6f5573bc54acab29316ef5df639d1, "tmp", Some(D::Tmp)),
    (0x773f91ef66d449b5bd83d683bf40ad16, "user-home", None),
    (0x0fc63daf848347728e793d69d8477de4, "linux-generic", None),
];

pub const SD_GPT_VAR: Id128 = Id128::make("4d21b016b53445c2a9fb5c16e091fd2d");

/// Canonical names come before their aliases, so that looking up a UUID finds
/// the canonical one.
pub static GPT_PARTITION_TYPE_TABLE: LazyLock<Vec<GptPartitionType>> = LazyLock::new(|| {
    let mut table = Vec::new();
    let mut add = |(arch, _, uuids): &ArchTypes, infix: &str| {
        for ((kind, suffix, designator), uuid) in ARCH_KINDS.iter().zip(uuids) {
            table.push(GptPartitionType {
                uuid: Id128::from_bytes(uuid.to_be_bytes()),
                name: Some(format!("{kind}{infix}{suffix}").leak()),
                arch: Some(*arch),
                designator: Some(*designator),
            });
        }
    };
    for t in ARCH_TYPES {
        for name in t.1 {
            add(t, &format!("-{name}"));
        }
    }
    for (arch, infix) in [
        (Some(native_architecture()), ""),
        (ARCHITECTURE_SECONDARY, "-secondary"),
    ] {
        if let Some(t) = ARCH_TYPES.iter().find(|t| Some(t.0) == arch) {
            add(t, infix);
        }
    }
    table.extend(
        OTHER_TYPES
            .iter()
            .map(|(uuid, name, designator)| GptPartitionType {
                uuid: Id128::from_bytes(uuid.to_be_bytes()),
                name: Some(name),
                arch: None,
                designator: *designator,
            }),
    );
    table
});

fn gpt_partition_type_find_by_uuid(id: Id128) -> Option<&'static GptPartitionType> {
    GPT_PARTITION_TYPE_TABLE.iter().find(|t| t.uuid == id)
}

pub fn gpt_partition_type_uuid_to_string(id: Id128) -> Option<&'static str> {
    gpt_partition_type_find_by_uuid(id)?.name
}

pub fn gpt_partition_type_uuid_to_string_harder(id: Id128) -> String {
    gpt_partition_type_uuid_to_string(id).map_or_else(|| id.to_uuid_string(), str::to_string)
}

/// Takes a name or a UUID, which may be one we do not know.
pub fn gpt_partition_type_from_string(s: &str) -> Result<GptPartitionType> {
    // Resolving by UUID once more turns an alias into the canonical name.
    let id = match GPT_PARTITION_TYPE_TABLE.iter().find(|t| t.name == Some(s)) {
        Some(t) => t.uuid,
        None => sd_id128_from_string(s)?,
    };
    Ok(gpt_partition_type_from_uuid(id))
}

pub fn gpt_partition_type_from_uuid(uuid: Id128) -> GptPartitionType {
    gpt_partition_type_find_by_uuid(uuid)
        .copied()
        .unwrap_or(GptPartitionType {
            uuid,
            name: None,
            arch: None,
            designator: None,
        })
}

/// The same kind of partition for another architecture, if there is one.
pub fn gpt_partition_type_override_architecture(
    t: GptPartitionType,
    arch: Architecture,
) -> GptPartitionType {
    let same = |x: &&GptPartitionType| x.designator == t.designator && x.arch == Some(arch);
    GPT_PARTITION_TYPE_TABLE
        .iter()
        .find(same)
        .copied()
        .unwrap_or(t)
}

pub fn gpt_partition_type_uuid_to_arch(id: Id128) -> Option<Architecture> {
    gpt_partition_type_find_by_uuid(id)?.arch
}

const GPT_LABEL_MAX: usize = 36;

pub fn gpt_partition_label_valid(s: &str) -> bool {
    utf8_to_utf16(s).iter().take_while(|c| **c != 0).count() <= GPT_LABEL_MAX
}

impl GptPartitionType {
    pub fn knows_read_only(&self) -> bool {
        self.designator
            .is_some_and(|d| !matches!(d, D::Esp | D::Swap))
    }

    pub fn knows_growfs(&self) -> bool {
        self.has_filesystem() && self.designator != Some(D::Esp)
    }

    pub fn knows_no_auto(&self) -> bool {
        self.designator
            .is_some_and(|d| !matches!(d, D::Esp | D::RootVeritySig | D::UsrVeritySig))
    }

    pub fn has_filesystem(&self) -> bool {
        self.designator
            .is_some_and(|d| !partition_mountpoints(d).is_empty())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_uuids_convert_both_ways() {
        for t in GPT_PARTITION_TYPE_TABLE.iter() {
            let found = gpt_partition_type_from_string(t.name.unwrap()).unwrap();
            assert_eq!(
                (found.uuid, found.arch, found.designator),
                (t.uuid, t.arch, t.designator)
            );
            assert_eq!(
                gpt_partition_type_from_string(&t.uuid.to_uuid_string()).unwrap(),
                found
            );
        }
    }

    #[test]
    fn aliases_resolve_to_the_canonical_name() {
        let name = |s: &str| gpt_partition_type_from_string(s).unwrap().name.unwrap();
        assert_eq!(name("root-amd64"), "root-x86-64");
        assert_eq!(name("usr-aarch64-verity"), "usr-arm64-verity");
        assert_eq!(name("root-ppc64el-verity-sig"), "root-ppc64-le-verity-sig");
    }

    #[test]
    fn architectures_can_be_overridden() {
        let x86 = gpt_partition_type_from_string("root-x86-64").unwrap();
        assert_eq!(
            gpt_partition_type_override_architecture(x86, Arm64).name,
            Some("root-arm64")
        );
        let esp = gpt_partition_type_from_string("esp").unwrap();
        assert_eq!(gpt_partition_type_override_architecture(esp, Arm64), esp);
    }

    #[test]
    fn labels_are_limited_in_utf16_units() {
        assert!(gpt_partition_label_valid(&"a".repeat(36)));
        assert!(!gpt_partition_label_valid(&"a".repeat(37)));
        assert!(!gpt_partition_label_valid(&"🐱".repeat(19)));
    }
}
