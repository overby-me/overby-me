//! Chains of filters: what LZMA packs, and what happens to the data before it.

use std::fmt;
use std::io::{self, Read, Write};

use lzma_rust2::filter::bcj::{BcjReader, BcjWriter};
use lzma_rust2::filter::delta::{DeltaReader, DeltaWriter};
use lzma_rust2::{
    EncodeMode, Lzma2Options, Lzma2Reader, Lzma2Writer, LzmaOptions, LzmaReader, LzmaWriter, MfType,
};

pub const MOST_FILTERS: usize = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Filter {
    /// With the distance.
    Delta(u32),
    /// With the address of the first byte.
    Branch(Machine, u32),
    Lzma1(Lzma),
    Lzma2(Lzma),
}

/// Whose programs a filter makes easier to pack, by turning relative addresses into absolute ones.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Machine {
    X86,
    PowerPc,
    Ia64,
    Arm,
    ArmThumb,
    Sparc,
    Arm64,
    RiscV,
}

const MACHINES: [(Machine, &str, u64, u32); 8] = [
    (Machine::X86, "x86", 4, 1),
    (Machine::PowerPc, "powerpc", 5, 4),
    (Machine::Ia64, "ia64", 6, 16),
    (Machine::Arm, "arm", 7, 4),
    (Machine::ArmThumb, "armthumb", 8, 2),
    (Machine::Sparc, "sparc", 9, 4),
    (Machine::Arm64, "arm64", 10, 4),
    (Machine::RiscV, "riscv", 11, 2),
];

impl Machine {
    /// Its name, its number in a header, and what its addresses are multiples of.
    fn properties(self) -> (&'static str, u64, u32) {
        let (_, name, id, alignment) = MACHINES[MACHINES
            .iter()
            .position(|(machine, ..)| *machine == self)
            .unwrap_or(0)];
        (name, id, alignment)
    }
}

const DELTA: u64 = 3;
const LZMA2: u64 = 0x21;

/// The settings of LZMA.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Lzma {
    pub dictionary: u32,
    /// Bits of the last byte, of the place for a literal, and of the place for the rest.
    pub lc: u32,
    pub lp: u32,
    pub pb: u32,
    pub is_fast: bool,
    pub nice: u32,
    pub finder: Finder,
    pub depth: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Finder {
    Hc4,
    Bt4,
}

impl Lzma {
    pub const SMALLEST_DICTIONARY: u32 = 4096;
    const LARGEST_DICTIONARY: u32 = (1 << 30) + (1 << 29);

    /// `-0` to `-9`, and `-e`.
    pub fn preset(level: u32, is_extreme: bool) -> Self {
        const DICTIONARIES: [u32; 10] = [18, 20, 21, 22, 22, 23, 23, 24, 25, 26];
        const DEPTHS: [u32; 4] = [4, 8, 24, 48];
        let settings = Self {
            dictionary: 1 << DICTIONARIES[level.min(9) as usize],
            lc: 3,
            lp: 0,
            pb: 2,
            is_fast: false,
            nice: 273,
            finder: Finder::Bt4,
            depth: 0,
        };
        match (level, is_extreme) {
            (3 | 5, true) => Self {
                nice: 192,
                ..settings
            },
            (_, true) => Self {
                depth: 512,
                ..settings
            },
            (0..=3, false) => Self {
                is_fast: true,
                finder: Finder::Hc4,
                nice: if level <= 1 { 128 } else { 273 },
                depth: DEPTHS[level as usize],
                ..settings
            },
            (4, false) => Self {
                nice: 16,
                ..settings
            },
            (5, false) => Self {
                nice: 32,
                ..settings
            },
            (_, false) => Self {
                nice: 64,
                ..settings
            },
        }
    }

    fn options(self) -> LzmaOptions {
        LzmaOptions::new(
            self.dictionary,
            self.lc,
            self.lp,
            self.pb,
            if self.is_fast {
                EncodeMode::Fast
            } else {
                EncodeMode::Normal
            },
            self.nice,
            match self.finder {
                Finder::Hc4 => MfType::Hc4,
                Finder::Bt4 => MfType::Bt4,
            },
            self.depth as i32,
        )
    }

    /// Of the encoder, in bytes: the table of the finder, a place for each byte of the dictionary in it, and the data itself.
    pub fn memory(self) -> u64 {
        const LARGEST_TABLE: u64 = 1 << 24;
        const REST: u64 = 3 << 19;
        let dictionary = u64::from(self.dictionary);
        let mut table = (dictionary.next_power_of_two() / 2).max(1 << 16);
        if table > LARGEST_TABLE {
            table /= 2;
        }
        let place = match self.finder {
            Finder::Hc4 => 4,
            Finder::Bt4 => 8,
        };
        table * 4 + dictionary * place + dictionary * 3 / 2 + REST
    }

    /// `preset=6e,dict=1MiB,…`, or only a preset.
    fn parse(text: &str) -> Result<Self, String> {
        let preset = |text: &str| {
            let (level, is_extreme) = match text.strip_suffix('e') {
                Some(level) => (level, true),
                None => (text, false),
            };
            let level = level.parse().ok().filter(|level| *level <= 9);
            level.map(|level| Self::preset(level, is_extreme))
        };
        let mut lzma = Self::preset(6, false);
        if let Some(only) = preset(text) {
            return Ok(only);
        }
        for (name, value) in pairs(text)? {
            let wrong = || format!("Unsupported value '{value}' for '{name}'");
            let number = |least: u32, most: u32| {
                let number = parse_size(value).and_then(|number| u32::try_from(number).ok());
                number
                    .filter(|number| (least..=most).contains(number))
                    .ok_or_else(wrong)
            };
            match name {
                "preset" => {
                    lzma = preset(value)
                        .ok_or_else(|| format!("Unsupported LZMA1/LZMA2 preset: {value}"))?
                }
                "dict" => {
                    lzma.dictionary = number(Self::SMALLEST_DICTIONARY, Self::LARGEST_DICTIONARY)?
                }
                "lc" => lzma.lc = number(0, 4)?,
                "lp" => lzma.lp = number(0, 4)?,
                "pb" => lzma.pb = number(0, 4)?,
                "nice" => lzma.nice = number(2, 273)?,
                "depth" => lzma.depth = number(0, u32::MAX)?,
                "mode" => {
                    lzma.is_fast = match value {
                        "fast" => true,
                        "normal" => false,
                        _ => return Err(wrong()),
                    }
                }
                "mf" => {
                    lzma.finder = match value {
                        // Those with shorter matches are not in the library, and find less.
                        "hc3" | "hc4" => Finder::Hc4,
                        "bt2" | "bt3" | "bt4" => Finder::Bt4,
                        _ => return Err(wrong()),
                    }
                }
                _ => return Err(format!("{name}: Invalid option name")),
            }
        }
        if lzma.lc + lzma.lp > 4 {
            return Err("The sum of lc and lp must not exceed 4".to_string());
        }
        Ok(lzma)
    }
}

fn pairs(text: &str) -> Result<Vec<(&str, &str)>, String> {
    let parts = text.split(',').filter(|part| !part.is_empty());
    parts
        .map(|part| {
            let pair = part.split_once('=').filter(|(_, value)| !value.is_empty());
            pair.ok_or_else(|| {
                format!("{text}: Options must be 'name=value' pairs separated with commas")
            })
        })
        .collect()
}

/// A number with a unit such as `10MiB`. All of them are powers of 1024.
pub fn parse_size(text: &str) -> Option<u64> {
    let digits = text.trim_end_matches(|c: char| c.is_ascii_alphabetic());
    let shift = match &text[digits.len()..] {
        "" => 0,
        "k" | "K" | "KB" | "kB" | "KiB" | "Ki" => 10,
        "m" | "M" | "MB" | "MiB" | "Mi" => 20,
        "g" | "G" | "GB" | "GiB" | "Gi" => 30,
        _ => return None,
    };
    let number: u64 = digits.parse().ok()?;
    number.checked_mul(1 << shift)
}

impl Filter {
    /// `x86` or `lzma2:dict=1MiB`, or with a `=` in between.
    pub fn parse(name: &str, options: &str) -> Result<Self, String> {
        let one = |wanted: &str| {
            let mut value = None;
            for (name, text) in pairs(options)? {
                if name != wanted {
                    return Err(format!("{name}: Invalid option name"));
                }
                value = Some((parse_size(text).and_then(|n| u32::try_from(n).ok()), text));
            }
            Ok(value)
        };
        let wrong = |option: &str, text: &str| format!("Unsupported value '{text}' for '{option}'");
        if let Some((machine, _, _, alignment)) = MACHINES.iter().find(|(_, n, ..)| *n == name) {
            let start = match one("start")? {
                None => 0,
                Some((Some(start), _)) if start % alignment == 0 => start,
                Some((_, text)) => return Err(wrong("start", text)),
            };
            return Ok(Self::Branch(*machine, start));
        }
        match name {
            "delta" => match one("dist")? {
                None => Ok(Self::Delta(1)),
                Some((Some(distance @ 1..=256), _)) => Ok(Self::Delta(distance)),
                Some((_, text)) => Err(wrong("dist", text)),
            },
            "lzma1" => Lzma::parse(options).map(Self::Lzma1),
            "lzma2" => Lzma::parse(options).map(Self::Lzma2),
            _ => Err(format!("{name}: Unknown filter name")),
        }
    }

    fn is_last(self) -> bool {
        matches!(self, Self::Lzma1(_) | Self::Lzma2(_))
    }

    /// As in the header of a block. None for what cannot be there.
    pub fn from_header(id: u64, properties: &[u8]) -> Option<Self> {
        Some(match (id, properties) {
            (DELTA, [distance]) => Self::Delta(u32::from(*distance) + 1),
            (LZMA2, [bits @ 0..=40]) => {
                let bits = u32::from(*bits);
                let size = u64::from(2 | bits & 1) << (bits / 2 + 11);
                Self::Lzma2(Lzma {
                    dictionary: u32::try_from(size).unwrap_or(u32::MAX),
                    ..Lzma::preset(6, false)
                })
            }
            _ => {
                let (machine, .., alignment) = MACHINES.iter().find(|(_, _, own, _)| *own == id)?;
                let start = match properties {
                    [] => 0,
                    start => u32::from_le_bytes(start.try_into().ok()?),
                };
                (start % alignment == 0).then_some(Self::Branch(*machine, start))?
            }
        })
    }

    /// Its number and its properties. LZMA1 is in no file of this format.
    pub fn to_header(self) -> Option<(u64, Vec<u8>)> {
        Some(match self {
            Self::Delta(distance) => (DELTA, vec![(distance - 1) as u8]),
            Self::Branch(machine, start) => {
                let bytes = if start == 0 {
                    Vec::new()
                } else {
                    start.to_le_bytes().to_vec()
                };
                (machine.properties().1, bytes)
            }
            Self::Lzma2(lzma) => {
                let size = |bits: &u8| u64::from(2 | u32::from(*bits) & 1) << (bits / 2 + 11);
                let bits = (0..40).find(|bits| size(bits) >= u64::from(lzma.dictionary));
                (LZMA2, vec![bits.unwrap_or(40)])
            }
            Self::Lzma1(_) => return None,
        })
    }
}

/// As `xz -lvv` shows it.
impl fmt::Display for Filter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Delta(distance) => write!(f, "--delta=dist={distance}"),
            Self::Branch(machine, start) => {
                write!(f, "--{}", machine.properties().0)?;
                if *start != 0 {
                    write!(f, "=start={start}")?;
                }
                Ok(())
            }
            Self::Lzma1(lzma) | Self::Lzma2(lzma) => {
                let number = if matches!(self, Self::Lzma1(_)) { 1 } else { 2 };
                write!(f, "--lzma{number}=dict=")?;
                match lzma.dictionary {
                    size if size % (1 << 20) == 0 => write!(f, "{}MiB", size >> 20),
                    size if size % (1 << 10) == 0 => write!(f, "{}KiB", size >> 10),
                    size => write!(f, "{size}"),
                }
            }
        }
    }
}

/// `x86 lzma2:dict=1MiB`, `x86--lzma2`, or a preset such as `9e`.
pub fn parse_chain(text: &str) -> Result<Vec<Filter>, String> {
    let text = text.trim();
    if text.starts_with(|c: char| c.is_ascii_digit())
        || text.starts_with('-') && !text.starts_with("--")
    {
        return Ok(vec![Filter::Lzma2(Lzma::parse(
            text.trim_start_matches('-'),
        )?)]);
    }
    let words = text.replace("--", " ");
    let chain: Result<Vec<Filter>, String> = words
        .split_whitespace()
        .map(|word| {
            let (name, options) = word.split_once([':', '=']).unwrap_or((word, ""));
            Filter::parse(name, options)
        })
        .collect();
    let chain = chain?;
    if chain.is_empty() {
        return Err(
            "Empty string is not allowed, try '6' if a default value is needed".to_string(),
        );
    }
    Ok(chain)
}

/// LZMA has to be there once, at the end, and there are at most four.
pub fn check_chain(chain: &[Filter]) -> bool {
    chain.len() <= MOST_FILTERS
        && chain.split_last().is_some_and(|(last, others)| {
            last.is_last() && !others.iter().any(|filter| filter.is_last())
        })
}

/// In bytes.
pub fn memory_to_unpack(chain: &[Filter]) -> u64 {
    const LZMA2: u64 = 66_200;
    const BRANCH: u64 = 1024;
    const DELTA: u64 = 352;
    let each = chain.iter().map(|filter| match filter {
        Filter::Lzma1(lzma) | Filter::Lzma2(lzma) => u64::from(lzma.dictionary) + LZMA2,
        Filter::Branch(..) => BRANCH,
        Filter::Delta(_) => DELTA,
    });
    each.sum()
}

/// What the chain has made, as it was before. The input ends behind its last byte.
pub fn reader<'a>(chain: &[Filter], input: impl Read + 'a) -> io::Result<Box<dyn Read + 'a>> {
    let unsupported = || io::Error::other("Unsupported filter chain or filter options");
    let (last, others) = chain.split_last().ok_or_else(unsupported)?;
    let mut data: Box<dyn Read + 'a> = match *last {
        Filter::Lzma2(lzma) => Box::new(Lzma2Reader::new(input, lzma.dictionary, None)),
        Filter::Lzma1(lzma) => {
            let Lzma {
                lc,
                lp,
                pb,
                dictionary,
                ..
            } = lzma;
            Box::new(LzmaReader::new(
                input,
                u64::MAX,
                lc,
                lp,
                pb,
                dictionary,
                None,
            )?)
        }
        _ => return Err(unsupported()),
    };
    for filter in others.iter().rev() {
        data = match *filter {
            Filter::Delta(distance) => Box::new(DeltaReader::new(data, distance as usize)),
            Filter::Branch(machine, start) => {
                let new = match machine {
                    Machine::X86 => BcjReader::new_x86,
                    Machine::PowerPc => BcjReader::new_ppc,
                    Machine::Ia64 => BcjReader::new_ia64,
                    Machine::Arm => BcjReader::new_arm,
                    Machine::ArmThumb => BcjReader::new_arm_thumb,
                    Machine::Sparc => BcjReader::new_sparc,
                    Machine::Arm64 => BcjReader::new_arm64,
                    Machine::RiscV => BcjReader::new_riscv,
                };
                Box::new(new(data, start as usize))
            }
            _ => return Err(unsupported()),
        };
    }
    Ok(data)
}

/// Something that holds back data until it is told that nothing more comes.
pub trait Packer: Write {
    fn finish(self: Box<Self>) -> io::Result<()>;
}

struct Lzma2Packer<W: Write>(Lzma2Writer<W>);
struct Lzma1Packer<W: Write>(LzmaWriter<W>);
struct DeltaPacker<'a>(DeltaWriter<Box<dyn Packer + 'a>>);
struct BranchPacker<'a>(BcjWriter<Box<dyn Packer + 'a>>);

macro_rules! pass_on {
    ($($type:ty, [$($generics:tt)*];)*) => { $(
        impl<$($generics)*> Write for $type {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.0.write(bytes)
            }

            fn flush(&mut self) -> io::Result<()> {
                self.0.flush()
            }
        }
    )* };
}
pass_on! {
    Lzma2Packer<W>, [W: Write];
    Lzma1Packer<W>, [W: Write];
    DeltaPacker<'_>, [];
    BranchPacker<'_>, [];
}

impl<W: Write> Packer for Lzma2Packer<W> {
    fn finish(self: Box<Self>) -> io::Result<()> {
        self.0.finish().map(drop)
    }
}

impl<W: Write> Packer for Lzma1Packer<W> {
    fn finish(self: Box<Self>) -> io::Result<()> {
        self.0.finish().map(drop)
    }
}

impl Packer for DeltaPacker<'_> {
    fn finish(self: Box<Self>) -> io::Result<()> {
        self.0.into_inner().finish()
    }
}

impl Packer for BranchPacker<'_> {
    fn finish(self: Box<Self>) -> io::Result<()> {
        self.0.finish()?.finish()
    }
}

pub fn writer<'a>(chain: &[Filter], output: impl Write + 'a) -> io::Result<Box<dyn Packer + 'a>> {
    let unsupported = || io::Error::other("Unsupported filter chain or filter options");
    let (last, others) = chain.split_last().ok_or_else(unsupported)?;
    let mut packer: Box<dyn Packer + 'a> = match *last {
        Filter::Lzma2(lzma) => {
            let options = Lzma2Options {
                lzma_options: lzma.options(),
                chunk_size: None,
            };
            Box::new(Lzma2Packer(Lzma2Writer::new(output, options)))
        }
        Filter::Lzma1(lzma) => Box::new(Lzma1Packer(LzmaWriter::new_no_header(
            output,
            &lzma.options(),
            true,
        )?)),
        _ => return Err(unsupported()),
    };
    for filter in others.iter().rev() {
        packer = match *filter {
            Filter::Delta(distance) => {
                Box::new(DeltaPacker(DeltaWriter::new(packer, distance as usize)))
            }
            Filter::Branch(machine, start) => {
                let new = match machine {
                    Machine::X86 => BcjWriter::new_x86,
                    Machine::PowerPc => BcjWriter::new_ppc,
                    Machine::Ia64 => BcjWriter::new_ia64,
                    Machine::Arm => BcjWriter::new_arm,
                    Machine::ArmThumb => BcjWriter::new_arm_thumb,
                    Machine::Sparc => BcjWriter::new_sparc,
                    Machine::Arm64 => BcjWriter::new_arm64,
                    Machine::RiscV => BcjWriter::new_riscv,
                };
                Box::new(BranchPacker(new(packer, start as usize)))
            }
            _ => return Err(unsupported()),
        };
    }
    Ok(packer)
}

/// The header of `.lzma`: the settings, the size of the dictionary, and that the size of the data is not known.
pub fn alone_writer<'a>(lzma: Lzma, output: impl Write + 'a) -> io::Result<Box<dyn Packer + 'a>> {
    Ok(Box::new(Lzma1Packer(LzmaWriter::new_use_header(
        output,
        &lzma.options(),
        None,
    )?)))
}

#[cfg(test)]
mod tests {
    use super::{Filter, Lzma, Machine, check_chain, parse_chain, parse_size, reader, writer};
    use std::io::{Read, Write};

    #[test]
    fn reads_chains() {
        let lzma = Lzma::preset(6, false);
        for (text, expected) in [
            ("9e", vec![Filter::Lzma2(Lzma::preset(9, true))]),
            (
                "x86 lzma2",
                vec![Filter::Branch(Machine::X86, 0), Filter::Lzma2(lzma)],
            ),
            (
                "--arm64=start=8--delta=dist=4 lzma2:dict=4KiB,lc=2,lp=1",
                vec![
                    Filter::Branch(Machine::Arm64, 8),
                    Filter::Delta(4),
                    Filter::Lzma2(Lzma {
                        dictionary: 4096,
                        lc: 2,
                        lp: 1,
                        ..lzma
                    }),
                ],
            ),
        ] {
            assert_eq!(parse_chain(text), Ok(expected), "{text}");
        }
        for text in [
            "",
            "x87",
            "lzma2:dict=1",
            "lzma2:lc=4,lp=1",
            "delta:dist=257",
            "arm:start=3",
            "lzma2:x",
            "x86:dist=1",
        ] {
            assert!(parse_chain(text).is_err(), "{text}");
        }
    }

    #[test]
    fn knows_which_chains_are_complete() {
        for (text, is_complete) in [
            ("lzma2", true),
            ("x86 delta arm lzma2", true),
            ("x86 delta arm sparc lzma2", false),
            ("x86", false),
            ("lzma2 x86", false),
            ("lzma1 lzma2", false),
        ] {
            assert_eq!(
                check_chain(&parse_chain(text).unwrap()),
                is_complete,
                "{text}"
            );
        }
    }

    #[test]
    fn unpacks_what_it_has_packed() {
        let data: Vec<u8> = (0..40_000u32)
            .flat_map(|n| (n * n / 7).to_le_bytes())
            .collect();
        for text in [
            "0",
            "lzma1",
            "delta:dist=4 lzma2:preset=1",
            "x86 arm64 riscv lzma2",
            "ia64 sparc powerpc lzma1",
            "arm armthumb lzma2:mode=fast,mf=hc4",
        ] {
            let chain = parse_chain(text).unwrap();
            for data in [&data[..], &data[..5], b""] {
                let mut packed = Vec::new();
                let mut packer = writer(&chain, &mut packed).unwrap();
                packer.write_all(data).unwrap();
                packer.finish().unwrap();
                let mut unpacked = Vec::new();
                reader(&chain, &packed[..])
                    .unwrap()
                    .read_to_end(&mut unpacked)
                    .unwrap();
                assert!(unpacked == data, "{text} with {}", data.len());
            }
        }
    }

    #[test]
    fn writes_headers_that_it_reads() {
        for filter in parse_chain("delta:dist=256 ia64:start=32 lzma2:dict=5MiB").unwrap() {
            let (id, properties) = filter.to_header().unwrap();
            let again = Filter::from_header(id, &properties).unwrap();
            match (filter, again) {
                (Filter::Lzma2(_), Filter::Lzma2(lzma)) => assert_eq!(lzma.dictionary, 6 << 20),
                _ => assert_eq!(again, filter),
            }
        }
        assert_eq!(Filter::from_header(0x21, &[41]), None);
        assert_eq!(Filter::from_header(7, &[2, 0, 0, 0]), None);
    }

    /// Xz says 13, 94 and 674 MiB.
    #[test]
    fn knows_the_memory() {
        let memory = |size| {
            let lzma = Lzma {
                dictionary: size,
                ..Lzma::preset(6, false)
            };
            lzma.memory() >> 20
        };
        assert_eq!([1 << 20, 8 << 20, 64 << 20].map(memory), [13, 93, 673]);
    }

    #[test]
    fn reads_sizes() {
        let sizes = ["10", "1KiB", "2M", "4x", ""].map(parse_size);
        assert_eq!(sizes, [Some(10), Some(1024), Some(2 << 20), None, None]);
    }
}
