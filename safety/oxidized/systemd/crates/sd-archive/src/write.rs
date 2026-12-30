//! `archive_write.c`: one entry after the other, header and contents.

use std::os::fd::BorrowedFd;

use sd_compress::Compression;

use crate::charset::Charset;
use crate::entry::Entry;
use crate::output::Output;
use crate::write_7zip::SevenZip;
use crate::write_iso9660::Iso9660;
use crate::write_pax::Pax;
use crate::write_zip::Zip;
use crate::{Error, Result};

/// The formats that libarchive knows by the suffix of a file name.
enum Format {
    Pax(Box<Pax>),
    Zip(Box<Zip>),
    SevenZip(Box<SevenZip>),
    Iso9660(Box<Iso9660>),
    /// ar and cpio cannot have what comes first in every archive of systemd's: a directory, or one without a size.
    Ar {
        started: bool,
    },
    Cpio,
}

/// The descriptor has to stay open as long as this is written to. If this is dropped without [`Self::finish`] the archive is brought to an
/// end nevertheless, as far as it goes.
pub struct Writer<'a> {
    out: Output<'a>,
    charset: Charset,
    format: Format,
    in_entry: bool,
    /// Nothing more can be written.
    closed: bool,
}

/// "%s: %s format cannot archive %s"
pub(crate) fn unsupported<T>(entry: &Entry, format: &str) -> Result<T> {
    let name = String::from_utf8_lossy(entry.pathname.as_deref().unwrap_or_default());
    let kind = match entry.filetype() {
        libc::S_IFDIR => "directories".into(),
        libc::S_IFLNK => "symbolic links".into(),
        libc::S_IFCHR => "character devices".into(),
        libc::S_IFBLK => "block devices".into(),
        libc::S_IFIFO => "named pipes".into(),
        libc::S_IFSOCK => "sockets".into(),
        _ => format!("files with mode 0{:o}", entry.mode),
    };
    Err(Error(format!(
        "{name}: {format} format cannot archive {kind}"
    )))
}

/// The format and the compression that libarchive writes for a file name.
fn by_suffix(filename: &str) -> Result<(Format, Compression)> {
    let tar = |c| Ok((Format::Pax(Box::new(Pax::new(true))), c));
    let has = |suffix: &str| filename.ends_with(suffix);
    if has(".zip") || has(".jar") {
        Ok((Format::Zip(Box::default()), Compression::None))
    } else if has(".7z") {
        Ok((Format::SevenZip(Box::default()), Compression::None))
    } else if has(".iso") {
        Ok((Format::Iso9660(Box::default()), Compression::None))
    } else if has(".cpio") {
        Ok((Format::Cpio, Compression::None))
    } else if has(".a") || has(".ar") {
        Ok((Format::Ar { started: false }, Compression::None))
    } else if has(".tar") {
        tar(Compression::None)
    } else if has(".tgz") || has(".tar.gz") {
        tar(Compression::Gzip)
    } else if has(".tar.bz2") {
        tar(Compression::Bzip2)
    } else if has(".tar.xz") {
        tar(Compression::Xz)
    } else if has(".tar.zst") {
        tar(Compression::Zstd)
    } else {
        Err(Error(format!("No such format '{filename}'")))
    }
}

/// What a file name stands for.
pub struct ArchiveFormat(Format, Compression);

impl ArchiveFormat {
    /// pax without a file name.
    pub fn new(filename: Option<&str>) -> Result<Self> {
        let (format, compression) = match filename {
            Some(filename) => by_suffix(filename)?,
            None => (Format::Pax(Box::new(Pax::new(false))), Compression::None),
        };
        Ok(Self(format, compression))
    }

    pub fn open(self, fd: BorrowedFd) -> Result<Writer> {
        Ok(Writer {
            out: Output::new(fd, self.1)?,
            charset: Charset::of_environment(),
            format: self.0,
            in_entry: false,
            closed: false,
        })
    }
}

impl Writer<'_> {
    /// Finishes the entry before.
    pub fn write_header(&mut self, entry: &Entry) -> Result {
        self.finish_entry()?;
        let (out, charset) = (&mut self.out, &self.charset);
        match &mut self.format {
            Format::Pax(f) => f.write_header(out, charset, entry)?,
            Format::Zip(f) => f.write_header(out, charset, entry)?,
            Format::SevenZip(f) => f.write_header(charset, entry)?,
            Format::Iso9660(f) => f.write_header(charset, entry)?,
            Format::Ar { started } => {
                if !*started {
                    *started = true;
                    out.write(b"!<arch>\n")?;
                }
                return Err("Regular file required for non-pseudo member".into());
            }
            Format::Cpio => return Err("Size required".into()),
        }
        self.in_entry = true;
        Ok(())
    }

    /// Contents of the entry. What is more than its size, and what is in its holes, is left out.
    pub fn write_data(&mut self, data: &[u8]) -> Result {
        match &mut self.format {
            Format::Pax(f) => f.write_data(&mut self.out, data),
            Format::Zip(f) => f.write_data(&mut self.out, data),
            Format::SevenZip(f) => f.write_data(data),
            Format::Iso9660(f) => f.write_data(data),
            Format::Ar { .. } | Format::Cpio => Ok(()),
        }
    }

    fn finish_entry(&mut self) -> Result {
        if !std::mem::take(&mut self.in_entry) {
            return Ok(());
        }
        match &mut self.format {
            Format::Pax(f) => f.finish_entry(&mut self.out),
            Format::Zip(f) => f.finish_entry(&mut self.out),
            Format::SevenZip(f) => f.finish_entry(),
            Format::Iso9660(f) => f.finish_entry(),
            Format::Ar { .. } | Format::Cpio => Ok(()),
        }
    }

    /// The end of the archive.
    pub fn finish(&mut self) -> Result {
        if std::mem::replace(&mut self.closed, true) {
            return Ok(());
        }
        self.finish_entry()?;
        match &mut self.format {
            Format::Pax(_) => self.out.write_zeros(1024)?,
            Format::Zip(f) => f.finish(&mut self.out)?,
            Format::SevenZip(f) => f.finish(&mut self.out)?,
            Format::Iso9660(f) => f.finish(&mut self.out, &self.charset)?,
            Format::Ar { .. } | Format::Cpio => {}
        }
        self.out.finish()
    }
}

impl Drop for Writer<'_> {
    fn drop(&mut self) {
        let _ = self.finish();
    }
}

#[cfg(test)]
#[path = "tests/write.rs"]
mod tests;
