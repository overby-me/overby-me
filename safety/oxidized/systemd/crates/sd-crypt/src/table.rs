//! The parameters of the targets, as the kernel's documentation of dm-crypt, dm-verity and dm-integrity describes them. What options
//! libcryptsetup makes of its flags is what one sees when it runs.

use std::fmt::Write;

use sd_basic::hexdecoct::{hexmem, unhexmem};
use sd_basic::memory_util::Erased;
use sd_basic::{Errno, Result};

use crate::dm::Target;
use crate::params::*;

/// The key of dm-crypt, in the table or in a keyring.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CryptKey {
    Inline(Erased),
    Keyring {
        size: usize,
        /// `logon` or `user`
        kind: String,
        description: String,
    },
}

impl CryptKey {
    pub fn size(&self) -> usize {
        match self {
            Self::Inline(key) => key.len(),
            Self::Keyring { size, .. } => *size,
        }
    }

    fn parse(s: &str) -> Option<Self> {
        if s == "-" {
            return Some(Self::Inline(Erased::default()));
        }
        let Some(rest) = s.strip_prefix(':') else {
            return unhexmem(s).ok().map(|k| Self::Inline(Erased::from(k)));
        };
        let mut parts = rest.splitn(3, ':');
        Some(Self::Keyring {
            size: parts.next()?.parse().ok()?,
            kind: parts.next()?.to_owned(),
            description: parts.next()?.to_owned(),
        })
    }

    /// Hexadecimal digits are written to where they stay: strings that grow would leave copies behind.
    pub fn append(&self, out: &mut Vec<u8>) {
        match self {
            Self::Inline(key) if key.is_empty() => out.push(b'-'),
            Self::Inline(key) => {
                for b in key.iter() {
                    out.push(sd_basic::hexdecoct::hexchar(b >> 4));
                    out.push(sd_basic::hexdecoct::hexchar(b & 15));
                }
            }
            Self::Keyring {
                size,
                kind,
                description,
            } => out.extend(format!(":{size}:{kind}:{description}").bytes()),
        }
    }
}

/// How dm-crypt is stacked on dm-integrity, or on a disk with room for tags.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CryptIntegrity {
    pub kind: String,
    /// Of the tag and the vector together, in bytes
    pub tag_size: u32,
    /// If it is not the default for this kind
    pub key_size: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CryptTable {
    pub cipher: String,
    pub key: CryptKey,
    pub iv_offset: u64,
    pub device: String,
    pub offset: u64,
    /// `CRYPT_ACTIVATE_*`
    pub flags: u32,
    pub sector_size: u32,
    pub large_iv: bool,
    pub integrity: Option<CryptIntegrity>,
}

const CRYPT_FLAGS: [(u32, &str); 6] = [
    (CRYPT_ACTIVATE_ALLOW_DISCARDS, "allow_discards"),
    (CRYPT_ACTIVATE_SAME_CPU_CRYPT, "same_cpu_crypt"),
    (
        CRYPT_ACTIVATE_SUBMIT_FROM_CRYPT_CPUS,
        "submit_from_crypt_cpus",
    ),
    (CRYPT_ACTIVATE_NO_READ_WORKQUEUE, "no_read_workqueue"),
    (CRYPT_ACTIVATE_NO_WRITE_WORKQUEUE, "no_write_workqueue"),
    (CRYPT_ACTIVATE_HIGH_PRIORITY, "high_priority"),
];

fn options(options: &[String]) -> String {
    if options.is_empty() {
        String::new()
    } else {
        format!(" {} {}", options.len(), options.join(" "))
    }
}

/// The optional parameters behind their number. `None` if it is not theirs.
fn split_options<'a>(mut fields: impl Iterator<Item = &'a str>) -> Option<Vec<&'a str>> {
    let Some(n) = fields.next() else {
        return Some(Vec::new());
    };
    let n: usize = n.parse().ok()?;
    let options: Vec<&str> = fields.collect();
    (options.len() == n).then_some(options)
}

impl CryptTable {
    pub fn target(&self, start: u64, size: u64) -> Target {
        let mut opts: Vec<String> = CRYPT_FLAGS
            .iter()
            .filter(|(flag, _)| self.flags & flag != 0)
            .map(|(_, name)| (*name).to_owned())
            .collect();
        if let Some(i) = &self.integrity {
            opts.push(format!("integrity:{}:{}", i.tag_size, i.kind));
            if let Some(size) = i.key_size {
                opts.push(format!("integrity_key_size:{size}"));
            }
        }
        if self.sector_size != 512 {
            opts.push(format!("sector_size:{}", self.sector_size));
        }
        if self.large_iv {
            opts.push("iv_large_sectors".to_owned());
        }
        let rest = format!(
            " {} {} {}{}",
            self.iv_offset,
            self.device,
            self.offset,
            options(&opts)
        );
        let key = 2 * self.key.size() + 128;
        let mut params = Vec::with_capacity(self.cipher.len() + 1 + key + rest.len());
        params.extend(self.cipher.bytes());
        params.push(b' ');
        self.key.append(&mut params);
        params.extend(rest.bytes());
        Target::new(start, size, "crypt", Erased::from(params))
    }

    pub fn parse(t: &Target) -> Option<Self> {
        if t.kind != "crypt" {
            return None;
        }
        let mut f = t.text()?.split_ascii_whitespace();
        let mut table = Self {
            cipher: f.next()?.to_owned(),
            key: CryptKey::parse(f.next()?)?,
            iv_offset: f.next()?.parse().ok()?,
            device: f.next()?.to_owned(),
            offset: f.next()?.parse().ok()?,
            flags: 0,
            sector_size: 512,
            large_iv: false,
            integrity: None,
        };
        for o in split_options(f)? {
            if let Some((flag, _)) = CRYPT_FLAGS.iter().find(|(_, name)| *name == o) {
                table.flags |= flag;
            } else if let Some(v) = o.strip_prefix("sector_size:") {
                table.sector_size = v.parse().ok()?;
            } else if o == "iv_large_sectors" {
                table.large_iv = true;
            } else if let Some(v) = o.strip_prefix("integrity:") {
                let (size, kind) = v.split_once(':')?;
                let i = table.integrity.get_or_insert_default();
                i.tag_size = size.parse().ok()?;
                i.kind = kind.to_owned();
            } else {
                let size = o.strip_prefix("integrity_key_size:")?;
                table.integrity.get_or_insert_default().key_size = Some(size.parse().ok()?);
            }
        }
        Some(table)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerityFec {
    pub device: String,
    /// In blocks, like the start
    pub blocks: u64,
    pub start: u64,
    pub roots: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerityTable {
    pub hash_type: u32,
    pub data_device: String,
    pub hash_device: String,
    pub data_block_size: u32,
    pub hash_block_size: u32,
    pub data_blocks: u64,
    /// The number of the block at which the hashes begin
    pub hash_start: u64,
    pub algorithm: String,
    pub root_hash: Vec<u8>,
    pub salt: Vec<u8>,
    /// `CRYPT_ACTIVATE_*`
    pub flags: u32,
    pub fec: Option<VerityFec>,
    /// The description of a key of the type `user`, which has a signature of the root hash.
    pub signature: Option<String>,
}

const VERITY_FLAGS: [(u32, &str); 5] = [
    (CRYPT_ACTIVATE_IGNORE_CORRUPTION, "ignore_corruption"),
    (
        CRYPT_ACTIVATE_RESTART_ON_CORRUPTION,
        "restart_on_corruption",
    ),
    (CRYPT_ACTIVATE_PANIC_ON_CORRUPTION, "panic_on_corruption"),
    (CRYPT_ACTIVATE_IGNORE_ZERO_BLOCKS, "ignore_zero_blocks"),
    (CRYPT_ACTIVATE_CHECK_AT_MOST_ONCE, "check_at_most_once"),
];

impl VerityTable {
    pub fn target(&self, size: u64) -> Target {
        let mut opts: Vec<String> = VERITY_FLAGS
            .iter()
            .filter(|(flag, _)| self.flags & flag != 0)
            .map(|(_, name)| (*name).to_owned())
            .collect();
        if let Some(fec) = &self.fec {
            for (name, value) in [
                ("use_fec_from_device", fec.device.clone()),
                ("fec_roots", fec.roots.to_string()),
                ("fec_blocks", fec.blocks.to_string()),
                ("fec_start", fec.start.to_string()),
            ] {
                opts.push(name.to_owned());
                opts.push(value);
            }
        }
        if let Some(description) = &self.signature {
            opts.push("root_hash_sig_key_desc".to_owned());
            opts.push(description.clone());
        }
        let salt = if self.salt.is_empty() {
            "-".to_owned()
        } else {
            hexmem(&self.salt)
        };
        let params = format!(
            "{} {} {} {} {} {} {} {} {} {salt}{}",
            self.hash_type,
            self.data_device,
            self.hash_device,
            self.data_block_size,
            self.hash_block_size,
            self.data_blocks,
            self.hash_start,
            self.algorithm,
            hexmem(&self.root_hash),
            options(&opts)
        );
        Target::new(0, size, "verity", Erased::from(params.into_bytes()))
    }

    pub fn parse(t: &Target) -> Option<Self> {
        if t.kind != "verity" {
            return None;
        }
        let mut f = t.text()?.split_ascii_whitespace();
        let mut table = Self {
            hash_type: f.next()?.parse().ok()?,
            data_device: f.next()?.to_owned(),
            hash_device: f.next()?.to_owned(),
            data_block_size: f.next()?.parse().ok()?,
            hash_block_size: f.next()?.parse().ok()?,
            data_blocks: f.next()?.parse().ok()?,
            hash_start: f.next()?.parse().ok()?,
            algorithm: f.next()?.to_owned(),
            root_hash: unhexmem(f.next()?).ok()?,
            salt: match f.next()? {
                "-" => Vec::new(),
                salt => unhexmem(salt).ok()?,
            },
            flags: 0,
            fec: None,
            signature: None,
        };
        let empty = VerityFec {
            device: String::new(),
            blocks: 0,
            start: 0,
            roots: 0,
        };
        let mut opts = split_options(f)?.into_iter();
        while let Some(o) = opts.next() {
            if let Some((flag, _)) = VERITY_FLAGS.iter().find(|(_, name)| *name == o) {
                table.flags |= flag;
                continue;
            }
            if o.contains("fec_") {
                let fec = table.fec.get_or_insert_with(|| empty.clone());
                let value = opts.next()?;
                match o {
                    "use_fec_from_device" => fec.device = value.to_owned(),
                    "fec_roots" => fec.roots = value.parse().ok()?,
                    "fec_blocks" => fec.blocks = value.parse().ok()?,
                    "fec_start" => fec.start = value.parse().ok()?,
                    _ => return None,
                }
                continue;
            }
            // Flags that we do not set are no reason to give up, but nobody would know what follows them.
            match o {
                "root_hash_sig_key_desc" => table.signature = Some(opts.next()?.to_owned()),
                "try_verify_in_tasklet" | "restart_on_error" | "panic_on_error" => {}
                _ => return None,
            }
        }
        Some(table)
    }
}

/// `hmac(sha256):KEY`, or without a key
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IntegrityAlgorithm {
    pub name: String,
    pub key: Erased,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IntegrityTable {
    pub device: String,
    /// In sectors
    pub offset: u64,
    pub tag_size: u32,
    /// `CRYPT_ACTIVATE_*`
    pub flags: u32,
    pub journal_sectors: u32,
    /// In percent, 0 for the kernel's own
    pub journal_watermark: u32,
    /// In milliseconds, 0 for the kernel's own
    pub journal_commit_time: u32,
    pub interleave_sectors: u32,
    pub sector_size: u32,
    pub buffer_sectors: u32,
    /// Whether the kernel knows how to lay out new volumes without two old mistakes
    pub fix_padding: bool,
    pub fix_hmac: bool,
    /// Whether what is discarded has tags as well, which older kernels do not know
    pub keyed_discards: bool,
    pub internal_hash: Option<IntegrityAlgorithm>,
    pub meta_device: Option<String>,
}

impl IntegrityTable {
    pub fn target(&self, size: u64) -> Target {
        let mode = if self.flags & CRYPT_ACTIVATE_RECOVERY != 0 {
            'R'
        } else if self.flags & CRYPT_ACTIVATE_INLINE_MODE != 0 {
            'I'
        } else if self.flags & CRYPT_ACTIVATE_NO_JOURNAL_BITMAP != 0 {
            'B'
        } else if self.flags & CRYPT_ACTIVATE_NO_JOURNAL != 0 {
            'D'
        } else {
            'J'
        };
        let mut opts = Vec::new();
        let mut number = |name: &str, value: u32| {
            if value != 0 {
                opts.push(format!("{name}:{value}"));
            }
        };
        number("journal_sectors", self.journal_sectors);
        // The bitmap has its own unit for both, in the same places.
        if mode == 'B' {
            number("sectors_per_bit", self.journal_watermark);
            number("bitmap_flush_interval", self.journal_commit_time);
        } else {
            number("journal_watermark", self.journal_watermark);
            number("commit_time", self.journal_commit_time);
        }
        number("interleave_sectors", self.interleave_sectors);
        if self.sector_size != 512 {
            number("block_size", self.sector_size);
        }
        number("buffer_sectors", self.buffer_sectors);
        if let Some(device) = &self.meta_device {
            opts.push(format!("meta_device:{device}"));
        }
        if self.fix_padding {
            opts.push("fix_padding".to_owned());
        }
        if self.fix_hmac {
            opts.push("fix_hmac".to_owned());
        }
        if self.flags & CRYPT_ACTIVATE_RECALCULATE != 0 {
            opts.push("recalculate".to_owned());
        }
        if self.flags & CRYPT_ACTIVATE_ALLOW_DISCARDS != 0 {
            let keyed = if self.keyed_discards { "_keyed" } else { "" };
            opts.push(format!("allow_discards{keyed}"));
        }
        let n = opts.len() + usize::from(self.internal_hash.is_some());
        let mut params = format!(
            "{} {} {} {mode} {n}",
            self.device, self.offset, self.tag_size
        );
        for o in &opts {
            let _ = write!(params, " {o}");
        }
        // Last, so that the vector is large enough and does not grow with the key in it.
        let secret = self.internal_hash.as_ref();
        let more = secret.map_or(0, |h| 2 * h.key.len() + h.name.len() + 32);
        let mut bytes = Vec::with_capacity(params.len() + more);
        bytes.extend(params.bytes());
        if let Some(h) = secret {
            bytes.extend(b" internal_hash:");
            bytes.extend(h.name.bytes());
            if !h.key.is_empty() {
                bytes.push(b':');
                CryptKey::Inline(h.key.clone()).append(&mut bytes);
            }
        }
        Target::new(0, size, "integrity", Erased::from(bytes))
    }

    /// Only what [`crate::CryptDevice::init_by_name()`] needs.
    pub fn parse(t: &Target) -> Option<Self> {
        if t.kind != "integrity" {
            return None;
        }
        let mut f = t.text()?.split_ascii_whitespace();
        let mut table = Self {
            device: f.next()?.to_owned(),
            offset: f.next()?.parse().ok()?,
            tag_size: match f.next()? {
                "-" => 0,
                size => size.parse().ok()?,
            },
            flags: 0,
            journal_sectors: 0,
            journal_watermark: 0,
            journal_commit_time: 0,
            interleave_sectors: 0,
            sector_size: 512,
            buffer_sectors: 0,
            fix_padding: false,
            fix_hmac: false,
            keyed_discards: false,
            internal_hash: None,
            meta_device: None,
        };
        table.flags |= match f.next()? {
            "J" => 0,
            "D" => CRYPT_ACTIVATE_NO_JOURNAL,
            "B" => CRYPT_ACTIVATE_NO_JOURNAL | CRYPT_ACTIVATE_NO_JOURNAL_BITMAP,
            "I" => CRYPT_ACTIVATE_NO_JOURNAL | CRYPT_ACTIVATE_INLINE_MODE,
            "R" => CRYPT_ACTIVATE_RECOVERY,
            _ => return None,
        };
        for o in split_options(f)? {
            let (name, value) = o.split_once(':').unwrap_or((o, ""));
            match name {
                "allow_discards" => table.flags |= CRYPT_ACTIVATE_ALLOW_DISCARDS,
                "allow_discards_keyed" => {
                    table.flags |= CRYPT_ACTIVATE_ALLOW_DISCARDS;
                    table.keyed_discards = true;
                }
                "recalculate" => table.flags |= CRYPT_ACTIVATE_RECALCULATE,
                "fix_padding" => table.fix_padding = true,
                "fix_hmac" => table.fix_hmac = true,
                "block_size" => table.sector_size = value.parse().ok()?,
                "meta_device" => table.meta_device = Some(value.to_owned()),
                "journal_sectors" => table.journal_sectors = value.parse().ok()?,
                "journal_watermark" | "sectors_per_bit" => {
                    table.journal_watermark = value.parse().ok()?;
                }
                "commit_time" | "bitmap_flush_interval" => {
                    table.journal_commit_time = value.parse().ok()?;
                }
                "interleave_sectors" => table.interleave_sectors = value.parse().ok()?,
                "buffer_sectors" => table.buffer_sectors = value.parse().ok()?,
                "internal_hash" => {
                    let (name, key) = value.split_once(':').unwrap_or((value, ""));
                    table.internal_hash = Some(IntegrityAlgorithm {
                        name: name.to_owned(),
                        key: Erased::from(unhexmem(key).ok()?),
                    });
                }
                _ => {}
            }
        }
        Some(table)
    }
}

/// `linear`: a part of another device
pub fn linear(size: u64, device: &str, offset: u64) -> Target {
    let params = format!("{device} {offset}");
    Target::new(0, size, "linear", Erased::from(params.into_bytes()))
}

pub fn linear_device(target: &Target) -> Option<&str> {
    let params = (target.kind == "linear").then(|| target.text())??;
    params.split_ascii_whitespace().next()
}

pub fn bad_table<T>(t: Option<T>) -> Result<T> {
    t.ok_or(Errno::ENOTSUP)
}

#[cfg(test)]
#[path = "tests/table.rs"]
mod tests;
