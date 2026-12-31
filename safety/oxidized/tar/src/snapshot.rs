//! The file of `--listed-incremental`: when the last backup was, and what was in each directory. GNU tar reads and writes the same.

use std::collections::HashMap;
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;

use crate::names;

/// Seconds and nanoseconds.
pub type Time = (i64, i64);

#[derive(Debug, Default, Clone)]
pub struct Snapshot {
    /// When the backup started. None if there was none.
    pub time: Option<Time>,
    /// By device and inode, which a directory keeps when it is renamed.
    pub directories: HashMap<(u64, u64), Directory>,
}

#[derive(Debug, Default, Clone, PartialEq)]
pub struct Directory {
    pub time: Time,
    pub name: PathBuf,
    /// With a letter for each: `Y` is in the archive, `N` is not as it did not change, `D` is a directory.
    pub children: Vec<(u8, String)>,
}

impl Snapshot {
    /// A file that is missing or empty stands for no backup yet.
    pub fn load(path: &str) -> io::Result<Self> {
        let content = match fs::read(names::to_path(path)) {
            Ok(content) => content,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(e),
        };
        if content.is_empty() {
            return Ok(Self::default());
        }
        let unknown = || io::Error::other("Unsupported incremental format");
        let start = content.iter().position(|byte| *byte == b'\n');
        let (version, rest) = content.split_at(start.ok_or_else(unknown)?);
        if !version.starts_with(b"GNU tar-") || !version.ends_with(b"-2") {
            return Err(unknown());
        }
        Self::parse(&rest[1..]).ok_or_else(|| io::Error::other("Unexpected EOF in snapshot file"))
    }

    fn parse(content: &[u8]) -> Option<Self> {
        let rest = &mut &content[..];
        let number = |field: &[u8]| str::from_utf8(field).ok()?.parse::<i64>().ok();
        let time = Some((number(field(rest)?)?, number(field(rest)?)?));
        let mut directories = HashMap::new();
        // The first one of a directory says whether it is on another computer.
        while !rest.is_empty() {
            field(rest)?;
            let time = (number(field(rest)?)?, number(field(rest)?)?);
            let id = (number(field(rest)?)? as u64, number(field(rest)?)? as u64);
            let name = names::to_path(&names::decode(field(rest)?));
            let mut children = Vec::new();
            loop {
                match field(rest)? {
                    [] => break,
                    [code, name @ ..] => children.push((*code, names::decode(name))),
                }
            }
            // One more is after the end of the list.
            field(rest)?;
            let directory = Directory {
                time,
                name,
                children,
            };
            directories.insert(id, directory);
        }
        Some(Self { time, directories })
    }

    pub fn save(&self, path: &str) -> io::Result<()> {
        fs::write(names::to_path(path), self.text())
    }

    fn text(&self) -> Vec<u8> {
        let (seconds, nanoseconds) = self.time.unwrap_or_default();
        let mut text = format!("GNU tar-1.35-2\n{seconds}\0{nanoseconds}\0").into_bytes();
        for ((device, inode), directory) in &self.directories {
            let (seconds, nanoseconds) = directory.time;
            text.extend(format!("0\0{seconds}\0{nanoseconds}\0{device}\0{inode}\0").bytes());
            text.extend(names::encode(&names::from_os(&directory.name)));
            text.push(0);
            for (code, name) in &directory.children {
                text.push(*code);
                text.extend(names::encode(name));
                text.push(0);
            }
            text.extend([0, 0]);
        }
        text
    }
}

/// What is there up to the next NUL.
fn field<'a>(rest: &mut &'a [u8]) -> Option<&'a [u8]> {
    let end = rest.iter().position(|byte| *byte == 0)?;
    let field = &rest[..end];
    *rest = &rest[end + 1..];
    Some(field)
}

/// Whether the content, or anything else about a file, can be another one than at that time.
pub fn is_changed(metadata: &fs::Metadata, time: Time) -> bool {
    (metadata.mtime(), metadata.mtime_nsec()) >= time
        || (metadata.ctime(), metadata.ctime_nsec()) >= time
}

#[cfg(test)]
mod tests {
    use super::{Directory, Snapshot};

    /// As GNU tar 1.35 has written them, after the version.
    const PARTS: [&[u8]; 3] = [
        b"1798725442\0925356838\0",
        b"0\x001798725442\0921871991\x0045\01547994\0e\0Ya\0Ds\0\0\0",
        b"0\x001798725442\x007\x0045\01547995\0e/s\0\0\0",
    ];

    #[test]
    fn reads_and_writes_what_gnu_tar_has() {
        let snapshot = Snapshot::parse(&PARTS.concat()).unwrap();
        assert_eq!(snapshot.time, Some((1_798_725_442, 925_356_838)));
        let expected = Directory {
            time: (1_798_725_442, 921_871_991),
            name: "e".into(),
            children: vec![(b'Y', "a".to_string()), (b'D', "s".to_string())],
        };
        assert_eq!(snapshot.directories[&(45, 1_547_994)], expected);
        let text = snapshot.text();
        assert_eq!(text.len(), b"GNU tar-1.35-2\n".len() + PARTS.concat().len());
        let again = Snapshot::parse(&text[b"GNU tar-1.35-2\n".len()..]).unwrap();
        assert_eq!(again.directories, snapshot.directories);
    }

    #[test]
    fn refuses_a_part_of_it() {
        let text = PARTS.concat();
        let whole = [PARTS[0].len(), text.len() - PARTS[2].len()];
        for end in (1..text.len()).filter(|end| !whole.contains(end)) {
            assert!(Snapshot::parse(&text[..end]).is_none(), "{end}");
        }
    }
}
