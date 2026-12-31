//! What the user wants.

use crate::check::Check;
use crate::container::{Packing, Unpacking};
use crate::filter::{Filter, Lzma, check_chain};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Compress,
    Decompress,
    Test,
    List,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    /// Whatever it is when unpacking, `.xz` when packing.
    Auto,
    Xz,
    Lzma,
    /// Only to unpack.
    Lzip,
    /// Without any header: only the user knows the filters.
    Raw,
}

/// Of `--threads`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Threads {
    /// As many as there are processors, and memory for.
    Auto,
    /// Without a block in memory.
    None,
    Some(usize),
}

/// The memory that is used at most, in bytes.
#[derive(Debug, Clone, Copy, Default)]
pub struct MemoryLimits {
    pub packing: Option<u64>,
    pub unpacking: Option<u64>,
}

#[derive(Debug, Clone)]
pub struct Options {
    pub mode: Mode,
    pub format: Format,
    pub stdout: bool,
    pub keep: bool,
    pub force: bool,
    pub single_stream: bool,
    /// Zeros become holes in a file.
    pub is_sparse: bool,
    /// In place of `.xz`. Has to be there for raw data.
    pub suffix: Option<String>,
    pub level: u32,
    /// `-e`: takes more time to become a little smaller.
    pub extreme: bool,
    /// Instead of a level.
    pub chain: Vec<Filter>,
    /// `--filters1` to `--filters9`, for `--block-list`.
    pub numbered_chains: [Option<Vec<Filter>>; 10],
    pub check: Option<Check>,
    pub ignores_check: bool,
    pub block_size: Option<u64>,
    /// The number of a chain, and a size.
    pub block_list: Vec<(usize, u64)>,
    pub threads: Threads,
    pub memory_limits: MemoryLimits,
    /// Smaller settings instead of an error if there is too little memory.
    pub adjusts: bool,
    pub verbose: u8,
    pub quiet: u8,
    pub no_warn: bool,
    /// For programs that read the output.
    pub robot: bool,
    pub files: Vec<String>,
}

impl Options {
    /// Some names of the program stand for options.
    pub fn defaults_for(name: &str) -> Self {
        let (mode, stdout, format) = match name {
            "unxz" | "unlzma" => (Mode::Decompress, false, Format::Auto),
            "xzcat" | "lzcat" => (Mode::Decompress, true, Format::Auto),
            "lzma" => (Mode::Compress, false, Format::Lzma),
            _ => (Mode::Compress, false, Format::Auto),
        };
        Self {
            mode,
            format,
            stdout,
            keep: false,
            force: false,
            single_stream: false,
            is_sparse: true,
            suffix: None,
            level: 6,
            extreme: false,
            chain: Vec::new(),
            numbered_chains: Default::default(),
            check: None,
            ignores_check: false,
            block_size: None,
            block_list: Vec::new(),
            threads: Threads::Auto,
            memory_limits: MemoryLimits::default(),
            adjusts: true,
            verbose: 0,
            quiet: 0,
            no_warn: false,
            robot: false,
            files: Vec::new(),
        }
    }

    /// The filters for all blocks that `--block-list` says nothing about.
    pub fn default_chain(&self) -> Vec<Filter> {
        if !self.chain.is_empty() {
            return self.chain.clone();
        }
        let lzma = Lzma::preset(self.level, self.extreme);
        match self.format {
            Format::Lzma => vec![Filter::Lzma1(lzma)],
            _ => vec![Filter::Lzma2(lzma)],
        }
    }

    pub fn unpacking(&self) -> Unpacking {
        Unpacking {
            ignores_check: self.ignores_check,
            is_single_stream: self.single_stream,
            memory_limit: self.memory_limits.unpacking,
        }
    }

    /// Or a message about what does not go together.
    pub fn packing(&self) -> Result<Packing, String> {
        let default = self.default_chain();
        let mut blocks = Vec::new();
        for (number, size) in &self.block_list {
            let chain = match number {
                0 => &default,
                number => self.numbered_chains[*number].as_ref().ok_or_else(|| {
                    format!("filter chain {number} used by --block-list but not specified with --filters{number}=")
                })?,
            };
            blocks.push((chain.clone(), *size));
        }
        if blocks.is_empty() {
            blocks.push((default, self.block_size.unwrap_or(u64::MAX)));
        }
        let is_xz = matches!(self.format, Format::Auto | Format::Xz);
        for (chain, _) in &blocks {
            if !check_chain(chain) {
                return Err("Unsupported filter chain or filter options".to_string());
            }
            if is_xz
                && chain
                    .iter()
                    .any(|filter| matches!(filter, Filter::Lzma1(_)))
            {
                return Err("LZMA1 cannot be used with the .xz format".to_string());
            }
        }
        let mut packing = Packing {
            check: self.check.unwrap_or(Check::Crc64),
            blocks,
            threads: None,
            largest_block: u64::MAX,
        };
        self.fit(&mut packing, is_xz)?;
        Ok(packing)
    }

    /// Chooses how many threads there are, and makes the dictionary smaller if the memory is too small.
    fn fit(&self, packing: &mut Packing, is_xz: bool) -> Result<(), String> {
        let largest = |packing: &mut Packing, value: fn(&Lzma) -> u64| {
            let lzmas = packing.blocks.iter().flat_map(|(chain, _)| chain);
            let values = lzmas.filter_map(|filter| match filter {
                Filter::Lzma1(lzma) | Filter::Lzma2(lzma) => Some(value(lzma)),
                _ => None,
            });
            values.max().unwrap_or(0)
        };
        if let Some(limit) = self.memory_limits.packing {
            while largest(packing, |lzma| lzma.memory()) > limit {
                let has_smaller = largest(packing, |lzma| u64::from(lzma.dictionary)) > 1 << 20;
                if !self.adjusts || !is_xz || !has_smaller {
                    return Err(
                        "Memory usage limit is too low for the given filter setup.".to_string()
                    );
                }
                for filter in packing.blocks.iter_mut().flat_map(|(chain, _)| chain) {
                    if let Filter::Lzma2(lzma) = filter {
                        lzma.dictionary = (lzma.dictionary / 2).max(1 << 20);
                    }
                }
            }
        }
        if !is_xz || self.threads == Threads::None {
            return Ok(());
        }
        const SMALLEST_BLOCK: u64 = 1 << 20;
        let dictionary = largest(packing, |lzma| u64::from(lzma.dictionary));
        let default = (3 * dictionary).max(SMALLEST_BLOCK);
        let listed = self
            .block_list
            .iter()
            .map(|(_, size)| *size)
            .filter(|size| *size != u64::MAX);
        packing.largest_block = self
            .block_size
            .unwrap_or(default)
            .max(listed.max().unwrap_or(0));
        let needed = largest(packing, |lzma| lzma.memory()) + 2 * packing.largest_block;
        let limit = self
            .memory_limits
            .packing
            .unwrap_or_else(|| physical_memory() / 4);
        let affordable = usize::try_from(limit / needed).unwrap_or(usize::MAX).max(1);
        packing.threads = Some(match self.threads {
            Threads::Some(threads) if self.memory_limits.packing.is_none() => threads,
            Threads::Some(threads) => threads.min(affordable),
            _ => std::thread::available_parallelism()
                .map_or(1, usize::from)
                .min(affordable),
        });
        Ok(())
    }
}

pub fn physical_memory() -> u64 {
    let [pages, size] =
        [libc::_SC_PHYS_PAGES, libc::_SC_PAGESIZE].map(|name| unsafe { libc::sysconf(name) });
    u64::try_from(pages).unwrap_or(0) * u64::try_from(size).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::{Format, Mode, Options, Threads};
    use crate::filter::{Filter, parse_chain};

    #[test]
    fn has_defaults_for_each_name() {
        let of = |name| {
            let options = Options::defaults_for(name);
            (options.mode, options.stdout, options.format)
        };
        assert_eq!(of("xz"), (Mode::Compress, false, Format::Auto));
        assert_eq!(of("unxz"), (Mode::Decompress, false, Format::Auto));
        assert_eq!(of("lzcat"), (Mode::Decompress, true, Format::Auto));
        assert_eq!(of("lzma"), (Mode::Compress, false, Format::Lzma));
    }

    #[test]
    fn fits_into_the_memory() {
        let mut options = Options::defaults_for("xz");
        options.threads = Threads::Some(8);
        assert_eq!(options.packing().unwrap().threads, Some(8));
        options.memory_limits.packing = Some(300 << 20);
        let packing = options.packing().unwrap();
        assert!(packing.threads.is_some_and(|threads| threads < 8));
        options.memory_limits.packing = Some(30 << 20);
        let packing = options.packing().unwrap();
        assert!(
            matches!(packing.blocks[0].0[..], [Filter::Lzma2(lzma)] if lzma.dictionary < 8 << 20)
        );
        options.adjusts = false;
        assert!(options.packing().is_err());
    }

    #[test]
    fn has_chains_for_blocks() {
        let mut options = Options::defaults_for("xz");
        options.block_list = vec![(1, 100), (0, u64::MAX)];
        assert!(options.packing().is_err());
        options.numbered_chains[1] = Some(parse_chain("x86 lzma2").unwrap());
        let blocks = options.packing().unwrap().blocks;
        assert_eq!(
            blocks
                .iter()
                .map(|(chain, _)| chain.len())
                .collect::<Vec<_>>(),
            [2, 1]
        );
    }
}
