//! How the headers of a member are written in each of the formats that `--format` has.

use std::fs::{File, Metadata};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::iter;
use std::os::unix::fs::MetadataExt;

use tar::{EntryType, GnuExtSparseHeader, Header};

use crate::glob::Rules;
use crate::{Args, SparseExtent, fill, metadata, names, output, set_checksum};

const BLOCK: usize = 512;
/// Of the fields for a name, for a user or group, and of the one that ustar has for the start of a long name.
const NAME: usize = 100;
const OWNER: usize = 32;
const PREFIX: usize = 155;
/// The largest numbers in the fields for an owner, and for a size or time.
const LARGEST_ID: u64 = 0o7_777_777;
const LARGEST_SIZE: u64 = 0o77_777_777_777;

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub enum Format {
    V7,
    OldGnu,
    #[default]
    Gnu,
    Ustar,
    Posix,
}

impl Format {
    pub fn parse(name: &str) -> Option<Self> {
        Some(match name {
            "v7" => Self::V7,
            "oldgnu" => Self::OldGnu,
            "gnu" => Self::Gnu,
            "ustar" => Self::Ustar,
            "posix" | "pax" => Self::Posix,
            _ => return None,
        })
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::V7 => "v7",
            Self::OldGnu => "oldgnu",
            Self::Gnu => "gnu",
            Self::Ustar => "ustar",
            Self::Posix => "posix",
        }
    }

    pub fn is_gnu(self) -> bool {
        matches!(self, Self::Gnu | Self::OldGnu)
    }

    /// In the old format of GNU tar a NUL has to be at the end.
    fn longest_name(self) -> usize {
        NAME - usize::from(self == Self::OldGnu)
    }

    /// Why a member with this name cannot be in such an archive.
    pub fn problem_with(self, name: &str) -> Option<String> {
        let name = names::encode(name);
        match self {
            Self::V7 if name.len() >= NAME => Some(format!(
                "file name is too long (max {}); not dumped",
                NAME - 1
            )),
            Self::Ustar if name.len() > PREFIX + NAME + 1 => {
                let longest = PREFIX + NAME + 1;
                Some(format!("file name is too long (max {longest}); not dumped"))
            }
            Self::Ustar if name.len() > NAME && split(&name).is_none() => {
                Some("file name is too long (cannot be split); not dumped".to_string())
            }
            _ => None,
        }
    }
}

/// The two parts of a long name in a header of ustar.
fn split(name: &[u8]) -> Option<(&[u8], &[u8])> {
    let end = name.len().min(PREFIX + 1);
    let end = end - usize::from(name.len() == end && name.last() == Some(&b'/'));
    let at = name[..end]
        .iter()
        .rposition(|byte| *byte == b'/')
        .filter(|at| *at > 0)?;
    let rest = &name[at + 1..];
    (1..=NAME)
        .contains(&rest.len())
        .then_some((&name[..at], rest))
}

/// What `--pax-option` says about extended headers.
#[derive(Debug, Clone, Default)]
pub struct PaxOptions {
    header_name: Option<String>,
    header_time: Option<i64>,
    /// Patterns for keywords that are left out.
    deleted: Vec<String>,
    /// For each member, instead of what would be there.
    replaced: Vec<(String, String)>,
    /// For the archive as a whole.
    global: Vec<(String, String)>,
}

impl PaxOptions {
    /// False if it is not one that this port has.
    pub fn add(&mut self, text: &str) -> bool {
        text.split(',').all(|option| {
            let Some((keyword, value)) = option.split_once('=') else {
                return false;
            };
            let value = value.to_string();
            match keyword.trim() {
                "delete" => self.deleted.push(value),
                "exthdr.name" => self.header_name = Some(value),
                "exthdr.mtime" => {
                    self.header_time = metadata::parse_time(&value);
                    return self.header_time.is_some();
                }
                keyword if keyword.contains("exthdr.") => return false,
                keyword => match keyword.strip_suffix(':') {
                    Some(keyword) => self.replaced.push((keyword.to_string(), value)),
                    None => self.global.push((keyword.to_string(), value)),
                },
            }
            true
        })
    }
}

/// The records of an extended header, such as `20 path=some/name`.
#[derive(Default)]
struct Records(Vec<u8>);

impl Records {
    fn add(&mut self, keyword: &str, value: &[u8], options: &PaxOptions) {
        let is_replaced = options
            .replaced
            .iter()
            .any(|(replaced, _)| replaced == keyword);
        let is_deleted = |pattern: &String| Rules::WHOLE.matches(pattern, keyword);
        if !is_replaced && !options.deleted.iter().any(is_deleted) {
            self.push(keyword, value);
        }
    }

    fn push(&mut self, keyword: &str, value: &[u8]) {
        let rest = [format!(" {keyword}=").as_bytes(), value, b"\n"].concat();
        // The number counts its own digits too.
        let digits = |length: usize| length.to_string().len();
        let length = (1..)
            .map(|n| rest.len() + n)
            .find(|length| rest.len() + digits(*length) == *length);
        self.0
            .extend(length.unwrap_or_default().to_string().bytes());
        self.0.extend(rest);
    }

    fn add_time(&mut self, keyword: &str, seconds: i64, nanoseconds: i64, options: &PaxOptions) {
        let is_before = seconds < 0;
        let (seconds, nanoseconds) = match (seconds, nanoseconds) {
            // Half a second after -2 is `-1.5`.
            (..0, 1..) => (seconds + 1, 1_000_000_000 - nanoseconds),
            whole => whole,
        };
        let sign = if seconds == 0 && is_before { "-" } else { "" };
        let fraction = format!(".{nanoseconds:09}");
        let fraction = fraction.trim_end_matches('0').trim_end_matches('.');
        self.add(
            keyword,
            format!("{sign}{seconds}{fraction}").as_bytes(),
            options,
        );
    }
}

/// Writes all that comes before the content of a member. `header` has what does not depend on the format. False if this member
/// cannot be in such an archive, about which there was a message then.
pub fn write_header(
    out: &mut impl Write,
    header: &mut Header,
    name: &str,
    link: Option<&[u8]>,
    metadata: Option<&Metadata>,
    args: &Args,
) -> io::Result<bool> {
    write_with_records(out, header, name, link, metadata, Records::default(), args)
}

fn write_with_records(
    out: &mut impl Write,
    header: &mut Header,
    name: &str,
    link: Option<&[u8]>,
    metadata: Option<&Metadata>,
    mut records: Records,
    args: &Args,
) -> io::Result<bool> {
    let format = args.format();
    let options = &args.pax_options;
    let bytes = names::encode(name);
    let is_long = |name: &[u8]| name.len() > format.longest_name();
    if matches!(format, Format::Ustar | Format::V7) {
        let numbers = [
            (header.uid()?, LARGEST_ID, "uid_t"),
            (header.gid()?, LARGEST_ID, "gid_t"),
            (header.entry_size()?, LARGEST_SIZE, "off_t"),
            (header.mtime()?, LARGEST_SIZE, "time_t"),
        ];
        if let Some((number, largest, kind)) = numbers.iter().find(|(n, largest, _)| n > largest) {
            output::report(&format!("value {number} out of {kind} range 0..{largest}"));
            return Ok(false);
        }
    }
    header.as_old_mut().linkname.fill(0);
    if let Some(link) = link {
        match format {
            _ if !is_long(link) => {}
            Format::Posix => records.add("linkpath", link, options),
            Format::Gnu | Format::OldGnu => write_long_name(out, b'K', link, args)?,
            Format::Ustar | Format::V7 => {
                let link = names::decode(link);
                output::report(&format!("{link}: link name is too long; not dumped"));
                return Ok(false);
            }
        }
        copy(
            &mut header.as_old_mut().linkname[..format.longest_name()],
            link,
        );
    }
    let mut prefix = None;
    let mut short = &bytes[..];
    if format == Format::Posix && (!bytes.is_ascii() || is_long(&bytes)) {
        records.add("path", &bytes, options);
    } else if format == Format::Ustar && is_long(&bytes) {
        (prefix, short) =
            split(&bytes).map_or((None, short), |(prefix, rest)| (Some(prefix), rest));
    } else if is_long(&bytes) {
        write_long_name(out, b'L', &bytes, args)?;
    }
    header.as_old_mut().name.fill(0);
    copy(
        &mut header.as_old_mut().name[..format.longest_name()],
        short,
    );
    if format == Format::Posix {
        add_records(&mut records, header, metadata, args)?;
    }
    if let Some(metadata) = metadata.filter(|_| format.is_gnu())
        && args.incremental
        && let Some(header) = header.as_gnu_mut()
    {
        header.set_atime(metadata.atime() as u64);
        header.set_ctime(metadata.ctime() as u64);
    }
    if let Some(metadata) = metadata.filter(|_| format == Format::OldGnu) {
        let mode = header.mode()?;
        header.set_mode(metadata.mode() & libc::S_IFMT | mode);
    }
    if !format.is_gnu() {
        // The same place in both: this one has no fields of its own behind it.
        let block = header.as_mut_bytes();
        block[345..].fill(0);
        let magic: &[u8] = if format == Format::V7 {
            &[0; 8]
        } else {
            b"ustar\x0000"
        };
        block[257..265].copy_from_slice(magic);
        if let Some(prefix) = prefix {
            block[345..345 + prefix.len()].copy_from_slice(prefix);
        }
        if format == Format::V7 {
            block[265..345].fill(0);
            if header.entry_type() == EntryType::Regular {
                header.as_mut_bytes()[156] = 0;
            }
        }
    }
    set_checksum(header);
    for (keyword, value) in options
        .replaced
        .iter()
        .rev()
        .filter(|_| format == Format::Posix)
    {
        records.push(keyword, &names::encode(value));
    }
    if !records.0.is_empty() {
        let own_time = match args.mtime_override {
            Some(time) => time,
            None => metadata.map_or(0, MetadataExt::mtime),
        };
        let time = options.header_time.unwrap_or(own_time);
        let template = options.header_name.as_deref().unwrap_or("%d/PaxHeaders/%f");
        write_records(out, b'x', &expand(template, name, args), time, &records.0)?;
    }
    out.write_all(header.as_bytes())?;
    Ok(true)
}

/// What a header has no room for, or that is not in it at all.
fn add_records(
    records: &mut Records,
    header: &mut Header,
    metadata: Option<&Metadata>,
    args: &Args,
) -> io::Result<()> {
    let options = &args.pax_options;
    let id = header.uid()?;
    if id > LARGEST_ID {
        records.add("uid", id.to_string().as_bytes(), options);
        header.set_uid(0);
    }
    let id = header.gid()?;
    if id > LARGEST_ID {
        records.add("gid", id.to_string().as_bytes(), options);
        header.set_gid(0);
    }
    let size = header.entry_size()?;
    if size > LARGEST_SIZE {
        records.add("size", size.to_string().as_bytes(), options);
        header.set_size(0);
    }
    if let Some(metadata) = metadata {
        let is_own_time = match args.mtime_override {
            Some(time) => args.clamp_mtime && metadata.mtime() < time,
            None => true,
        };
        let nanoseconds = if is_own_time {
            metadata.mtime_nsec()
        } else {
            0
        };
        let time = header.mtime()?;
        if nanoseconds != 0 || time > LARGEST_SIZE {
            records.add_time("mtime", time as i64, nanoseconds, options);
        }
        if time > LARGEST_SIZE {
            header.set_mtime(0);
        }
        records.add_time("atime", metadata.atime(), metadata.atime_nsec(), options);
        records.add_time("ctime", metadata.ctime(), metadata.ctime_nsec(), options);
        if !args.numeric_owner {
            let (user, group) = args.new_owner_names(metadata);
            for (keyword, name) in [("uname", user), ("gname", group)] {
                if name.len() > OWNER || !name.is_ascii() {
                    records.add(keyword, &names::encode(&name), options);
                }
            }
        }
    }
    Ok(())
}

fn copy(field: &mut [u8], name: &[u8]) {
    iter::zip(field, name).for_each(|(to, from)| *to = *from);
}

/// What GNU tar puts before a member whose name, or that of what it links to, is too long for the header.
fn write_long_name(out: &mut impl Write, kind: u8, name: &[u8], args: &Args) -> io::Result<()> {
    let mut header = Header::new_gnu();
    header.set_entry_type(EntryType::new(kind));
    header.set_size(name.len() as u64 + 1);
    let is_old = args.format() == Format::OldGnu;
    header.set_mode(if is_old { libc::S_IFREG | 0o644 } else { 0o644 });
    header.set_uid(0);
    header.set_gid(0);
    header.set_mtime(0);
    if let Some(header) = header.as_gnu_mut().filter(|_| !args.numeric_owner) {
        fill(&mut header.uname, "root");
        fill(&mut header.gname, "root");
    }
    copy(&mut header.as_old_mut().name, b"././@LongLink");
    set_checksum(&mut header);
    out.write_all(header.as_bytes())?;
    write_padded(out, &[name, b"\0"].concat())
}

/// For `NAME=VALUE` of `--pax-option`, which count for the archive as a whole.
pub fn write_global(out: &mut impl Write, args: &Args) -> io::Result<()> {
    let mut records = Records::default();
    for (keyword, value) in &args.pax_options.global {
        records.push(keyword, &names::encode(value));
    }
    if records.0.is_empty() {
        return Ok(());
    }
    let directory = std::env::var_os("TMPDIR").map_or("/tmp".to_string(), names::from_os);
    write_records(
        out,
        b'g',
        &format!("{directory}/GlobalHead.1"),
        metadata::now(),
        &records.0,
    )
}

fn write_records(
    out: &mut impl Write,
    kind: u8,
    name: &str,
    time: i64,
    records: &[u8],
) -> io::Result<()> {
    let mut header = Header::new_ustar();
    copy(&mut header.as_old_mut().name, &names::encode(name));
    header.set_entry_type(EntryType::new(kind));
    header.set_size(records.len() as u64);
    header.set_mode(0o644);
    header.set_uid(0);
    header.set_gid(0);
    header.set_mtime(time.max(0) as u64);
    set_checksum(&mut header);
    out.write_all(header.as_bytes())?;
    write_padded(out, records)
}

fn write_padded(out: &mut impl Write, bytes: &[u8]) -> io::Result<()> {
    out.write_all(bytes)?;
    out.write_all(&vec![0; bytes.len().next_multiple_of(BLOCK) - bytes.len()])
}

/// A name from a template: `%d` is the directory, `%f` the last part, `%p` the process.
fn expand(template: &str, name: &str, args: &Args) -> String {
    let trimmed = name.trim_end_matches('/');
    let (directory, last) = match trimmed.rsplit_once('/') {
        Some((directory, last)) => (directory, last),
        None => (".", trimmed),
    };
    let directory = if args.absolute_names {
        directory
    } else {
        directory.trim_start_matches('/')
    };
    let mut result = String::new();
    let mut chars = template.chars();
    while let Some(c) = chars.next() {
        match (c, c == '%') {
            (_, true) => match chars.next() {
                Some('d') => result += directory,
                Some('f') => result += last,
                Some('p') => result += &std::process::id().to_string(),
                Some('%') | None => result.push('%'),
                Some(other) => result.extend(['%', other]),
            },
            (c, _) => result.push(c),
        }
    }
    result.trim_end_matches('/').to_string()
}

/// A file with holes, of which only the rest is written. The formats without a way for that do not come here.
pub fn write_sparse(
    out: &mut impl Write,
    header: &mut Header,
    name: &str,
    metadata: &Metadata,
    file: &mut File,
    extents: &[SparseExtent],
    args: &Args,
) -> io::Result<()> {
    let on_tape: u64 = extents.iter().map(|extent| extent.length).sum();
    if args.format() == Format::Posix {
        write_posix_map(out, header, name, metadata, on_tape, extents, args)?;
    } else {
        write_gnu_map(out, header, name, metadata, on_tape, extents, args)?;
    }
    for extent in extents {
        file.seek(SeekFrom::Start(extent.offset))?;
        let copied = io::copy(&mut Read::by_ref(file).take(extent.length), out)?;
        // It can be shorter by now. The archive stays valid then.
        let missing = extent.length.next_multiple_of(BLOCK as u64) - copied;
        io::copy(&mut io::repeat(0).take(missing), out)?;
    }
    Ok(())
}

fn write_posix_map(
    out: &mut impl Write,
    header: &mut Header,
    name: &str,
    metadata: &Metadata,
    on_tape: u64,
    extents: &[SparseExtent],
    args: &Args,
) -> io::Result<()> {
    let options = &args.pax_options;
    let version = args.sparse_version.unwrap_or((1, 0));
    let numbers = extents
        .iter()
        .flat_map(|extent| [extent.offset, extent.length]);
    let numbers: Vec<String> = numbers.map(|number| number.to_string()).collect();
    let (size, count) = (metadata.len().to_string(), extents.len().to_string());
    let (size, count) = (size.as_bytes(), count.as_bytes());
    let stored_name = expand("%d/GNUSparseFile.%p/%f", name, args);
    let mut records = Records::default();
    let mut map = Vec::new();
    match version {
        (0, minor) => {
            records.add("GNU.sparse.size", size, options);
            records.add("GNU.sparse.numblocks", count, options);
            if minor == 0 {
                for pair in numbers.chunks(2) {
                    records.add("GNU.sparse.offset", pair[0].as_bytes(), options);
                    records.add("GNU.sparse.numbytes", pair[1].as_bytes(), options);
                }
            } else {
                records.add("GNU.sparse.name", &names::encode(name), options);
                records.add("GNU.sparse.map", numbers.join(",").as_bytes(), options);
            }
        }
        (major, minor) => {
            records.add("GNU.sparse.major", major.to_string().as_bytes(), options);
            records.add("GNU.sparse.minor", minor.to_string().as_bytes(), options);
            records.add("GNU.sparse.name", &names::encode(name), options);
            records.add("GNU.sparse.realsize", size, options);
            let lines = iter::once(extents.len().to_string()).chain(numbers);
            write_padded(
                &mut map,
                lines.map(|line| line + "\n").collect::<String>().as_bytes(),
            )?;
        }
    }
    let name = if version == (0, 0) {
        name
    } else {
        &stored_name
    };
    header.set_size(on_tape + map.len() as u64);
    write_with_records(out, header, name, None, Some(metadata), records, args)?;
    out.write_all(&map)
}

fn write_gnu_map(
    out: &mut impl Write,
    header: &mut Header,
    name: &str,
    metadata: &Metadata,
    on_tape: u64,
    extents: &[SparseExtent],
    args: &Args,
) -> io::Result<()> {
    header.set_entry_type(EntryType::GNUSparse);
    header.set_size(on_tape);
    let gnu = header.as_gnu_mut().ok_or(io::ErrorKind::InvalidInput)?;
    gnu.set_real_size(metadata.len());
    let (own, more) = extents.split_at(extents.len().min(gnu.sparse.len()));
    for (field, extent) in iter::zip(&mut gnu.sparse, own) {
        field.set_offset(extent.offset);
        field.set_length(extent.length);
    }
    gnu.set_is_extended(!more.is_empty());
    write_header(out, header, name, None, Some(metadata), args)?;
    let mut rest = more;
    while !rest.is_empty() {
        let mut block = GnuExtSparseHeader::new();
        let (own, more) = rest.split_at(rest.len().min(block.sparse.len()));
        for (field, extent) in iter::zip(&mut block.sparse, own) {
            field.set_offset(extent.offset);
            field.set_length(extent.length);
        }
        rest = more;
        block.set_is_extended(!rest.is_empty());
        out.write_all(block.as_bytes())?;
    }
    Ok(())
}
