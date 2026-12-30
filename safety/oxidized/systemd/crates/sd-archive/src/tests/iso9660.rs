//! The images are compared with libarchive's in `tests/versus_libarchive`. Here is a small reader, which only believes what an image
//! says twice.

use std::fs::File;
use std::os::fd::{AsFd, FromRawFd};
use std::os::unix::fs::FileExt;

use sd_compress::Compression;

use super::names::{Identifier, clean_path, make_unique};
use super::*;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Found {
    mode: u32,
    size: u32,
    location: u32,
    symlink: Vec<u8>,
    fields: Vec<[u8; 2]>,
    moved_to: Option<u32>,
}

fn both(b: &[u8]) -> u32 {
    let little = u32::from_le_bytes(b[..4].try_into().unwrap());
    assert_eq!(little, u32::from_be_bytes(b[4..8].try_into().unwrap()));
    little
}

struct Image(Vec<u8>);

impl Image {
    fn blocks(&self, location: u32, size: u32) -> &[u8] {
        &self.0[location as usize * BLOCK..][..size as usize]
    }

    /// One for each entry of a directory, with its Rock Ridge name, or that of Joliet
    fn directory(&self, location: u32, size: u32, is_joliet: bool) -> Vec<(Vec<u8>, Found)> {
        let mut l = Vec::new();
        for block in self.blocks(location, size).chunks(BLOCK) {
            let mut rest = block;
            while rest[0] != 0 {
                let (r, others) = rest.split_at(rest[0].into());
                rest = others;
                let id = &r[33..33 + usize::from(r[32])];
                let mut found = Found {
                    location: both(&r[2..]),
                    size: both(&r[10..]),
                    mode: if r[25] & 2 != 0 { libc::S_IFDIR } else { 0 },
                    ..Found::default()
                };
                let mut name = id.to_vec();
                if !is_joliet {
                    let rock_ridge = self.fields(&r[33 + (id.len() | 1)..], &mut found);
                    if !matches!(id, [0 | 1]) {
                        name = rock_ridge;
                    }
                }
                l.push((name, found));
            }
            assert!(rest.iter().all(|b| *b == 0));
        }
        l
    }

    /// The name that they say
    fn fields(&self, fields: &[u8], found: &mut Found) -> Vec<u8> {
        let mut name = Vec::new();
        let mut rest = fields;
        let mut next = None;
        loop {
            if rest.len() < 4 {
                let Some((location, offset, size)) = next.take() else {
                    return name;
                };
                let end: u32 = offset + size;
                assert!(end as usize <= BLOCK);
                rest = &self.blocks(location, end)[offset as usize..];
            }
            let (field, others) = rest.split_at(rest[2].into());
            rest = others;
            let data = &field[4..];
            match &field[..2] {
                b"CE" => next = Some((both(data), both(&data[8..]), both(&data[16..]))),
                b"NM" => name.extend(&data[1..]),
                b"PX" => found.mode = both(data),
                b"CL" => found.moved_to = Some(both(data)),
                b"SL" => {
                    // As libarchive, which has no slash between two fields
                    let mut separator = &b""[..];
                    let mut components = &data[1..];
                    while let [flags, n, others @ ..] = components {
                        let (text, others) = others.split_at((*n).into());
                        components = others;
                        found.symlink.extend(separator);
                        separator = if matches!(flags, 1 | 8) { b"" } else { b"/" };
                        found.symlink.extend(match flags {
                            0 | 1 => text,
                            2 => b".",
                            4 => b"..",
                            8 => b"/",
                            _ => panic!("{flags}"),
                        });
                    }
                    // As Linux, which has one unless the component goes on
                    let is_last = data[0] == 0;
                    assert!(is_last || matches!(separator, b""), "{:?}", found.symlink);
                }
                _ => {}
            }
            found.fields.push(field[..2].try_into().unwrap());
        }
    }

    /// Everything, by path. Directories that moved are where they were.
    fn tree(&self, is_joliet: bool) -> BTreeMap<Vec<u8>, Found> {
        let descriptor = if is_joliet { 17 } else { 16 };
        let root = &self.blocks(descriptor, 2048)[156..];
        let mut todo = vec![(vec![], both(&root[2..]), both(&root[10..]))];
        let mut all = BTreeMap::new();
        while let Some((path, location, size)) = todo.pop() {
            let entries = self.directory(location, size, is_joliet);
            assert_eq!(
                (&entries[0].0[..], entries[0].1.location),
                (&[0][..], location)
            );
            assert_eq!(entries[1].0, [1]);
            for (name, mut found) in entries.into_iter().skip(2) {
                let path = [&path[..], &name].join(&b'/');
                if found.fields.contains(b"RE") {
                    continue;
                }
                if let Some(location) = found.moved_to {
                    // The first record of the directory says how large it is.
                    let itself = self.blocks(location, 2048);
                    found.location = location;
                    found.size = both(&itself[10..]);
                    assert_eq!(found.mode & libc::S_IFMT, libc::S_IFDIR);
                }
                if found.mode & libc::S_IFMT == libc::S_IFDIR {
                    todo.push((path.clone(), found.location, found.size));
                }
                assert_eq!(all.insert(path, found), None);
            }
        }
        all
    }
}

fn entry(path: &str, mode: u32) -> Entry {
    let mut e = Entry::new();
    e.pathname = Some(path.into());
    e.mode = mode;
    e
}

fn write(entries: &[(Entry, &[u8])]) -> Result<Image> {
    // SAFETY: the name is a string, and the descriptor is new.
    let out = unsafe { File::from_raw_fd(libc::memfd_create(c"iso".as_ptr(), 0)) };
    let mut iso = Iso9660::default();
    for (e, data) in entries {
        iso.write_header(&Charset::Utf8, e)?;
        iso.write_data(data)?;
        iso.finish_entry()?;
    }
    let mut output = Output::new(out.as_fd(), Compression::None)?;
    iso.finish(&mut output, &Charset::Utf8)?;
    output.finish()?;
    drop(output);
    let mut data = vec![0; out.metadata().unwrap().len() as usize];
    out.read_exact_at(&mut data, 0).unwrap();
    assert_eq!(data.len() % BLOCK, 0);
    assert_eq!(both(&data[16 * BLOCK + 80..]) as usize, data.len() / BLOCK);
    Ok(Image(data))
}

fn names(image: &Image) -> Vec<String> {
    let names = image.tree(false).into_keys();
    names.map(|n| String::from_utf8(n).unwrap()).collect()
}

const DIR: u32 = libc::S_IFDIR | 0o755;
const FILE: u32 = libc::S_IFREG | 0o640;

#[test]
fn an_image() {
    let mut e = entry("./dir/file.text", FILE);
    e.set_size(5000);
    let mut l = entry("./link", libc::S_IFLNK);
    l.set_symlink(b"/../a//./b/");
    let image = write(&[
        (entry(".", DIR), b""),
        (entry("./dir", DIR), b""),
        (e, b"hello"),
        (l, b""),
        (entry("./\u{e9}", libc::S_IFIFO), b""),
    ])
    .unwrap();
    let tree = image.tree(false);
    assert_eq!(
        names(&image),
        ["/dir", "/dir/file.text", "/link", "/\u{e9}"]
    );
    // Everybody can read it, nobody can write.
    assert_eq!(tree[&b"/dir"[..]].mode, libc::S_IFDIR | 0o555);
    let file = &tree[&b"/dir/file.text"[..]];
    assert_eq!((file.mode, file.size), (libc::S_IFREG | 0o444, 5000));
    let contents = image.blocks(file.location, 5000);
    assert!(contents.starts_with(b"hello\0") && contents[5..].iter().all(|b| *b == 0));
    assert_eq!(tree[&b"/link"[..]].symlink, b"/../a//./b/");
    let utf16 = |s: &str| -> Vec<u8> { s.encode_utf16().flat_map(u16::to_be_bytes).collect() };
    let joliet = image.tree(true);
    let path = [&b"/"[..], &utf16("dir"), b"/", &utf16("file.text")].concat();
    assert_eq!(joliet[&path].location, file.location);
    let e = [&b"/"[..], &utf16("\u{e9}")].concat();
    assert!(joliet.contains_key(&e));
}

/// More than fits into a record, and into the block behind the directory
#[test]
fn long_names_and_links() {
    let name = "n".repeat(200);
    for size in (1..1200).step_by(7).chain(4000..4100) {
        let mut l = entry("link", libc::S_IFLNK);
        let part = ["0123456789abcdef/", "ab/../", "./", "////x"][size % 4];
        let target = part.repeat(9000)[..size].to_owned();
        l.set_symlink(target.as_bytes());
        let entries = [
            (l, &b""[..]),
            (entry(&name, FILE), b""),
            (entry("z", DIR), b""),
        ];
        let image = write(&entries).unwrap();
        let tree = image.tree(false);
        assert_eq!(tree.len(), 3);
        // One slash is missing at the start if there are several.
        let target = target.replacen("//", "/", usize::from(target.starts_with("//")));
        assert_eq!(tree[&b"/link"[..]].symlink, target.as_bytes(), "{size}");
        assert!(tree.contains_key(format!("/{name}").as_bytes()));
    }
}

/// These are not in the way of others, also if they are too deep a second time, where libarchive fails.
#[test]
fn deep_directories() {
    for levels in [6usize, 7, 8, 9, 13, 14, 25] {
        let mut entries = Vec::new();
        let mut path = String::new();
        // libarchive crashes if there is something else in front of it.
        entries.push((entry("a", FILE), &b""[..]));
        entries.push((entry("rr_moved", DIR), b""));
        let mut expected = vec!["/a".to_owned(), "/rr_moved".to_owned()];
        for i in 0..levels {
            path += &format!("/d{i}");
            entries.push((entry(&path, DIR), b""));
            entries.push((entry(&format!("{path}/f"), FILE), b""));
            expected.extend([path.clone(), format!("{path}/f")]);
        }
        let image = write(&entries).unwrap();
        expected.sort();
        assert_eq!(names(&image), expected, "{levels}");
        let deepest = image
            .tree(false)
            .values()
            .filter(|f| f.moved_to.is_some())
            .count();
        assert_eq!(deepest, (levels.max(7) - 7).div_ceil(6), "{levels}");
    }
    // Two of the same name cannot move.
    let deep = |name: &str| entry(&format!("{name}/2/3/4/5/6/7/8"), DIR);
    let r = write(&[(deep("a"), b""), (deep("b"), b"")]);
    assert_eq!(r.err(), Some("Unable to insert rr_moved entry".into()));
    let r = write(&[(entry("rr_moved", FILE), b""), (deep("b"), b"")]);
    let e = "Unable to relocate directories into rr_moved: the existing entry is not a directory";
    assert_eq!(r.err(), Some(e.into()));
}

#[test]
fn what_is_refused() {
    let error = |entries: &[(Entry, &[u8])]| write(entries).err().unwrap().0;
    let file = (entry("a", FILE), &b""[..]);
    assert_eq!(
        error(&[file.clone(), (entry("./a/b", FILE), b"")]),
        "`a' is not directory, we cannot insert `./a/b' "
    );
    assert_eq!(
        error(&[file.clone(), (entry("./a", DIR), b"")]),
        "Found duplicate entries `a' and its file type is different"
    );
    // Joliet has no more than 64 characters of a name.
    let ok = format!("{}/{}", "x".repeat(200), "y".repeat(200));
    assert!(write(&[(entry(&ok, FILE), b"")]).is_ok());
    let path = ["x"; 4].map(|x| x.repeat(60)).join("/");
    assert_eq!(
        error(&[(entry(&path, FILE), b"")]),
        format!(
            "The regulation of Joliet extensions; A length of a full-pathname of `{path}' is \
             longer than 240 bytes, (p=184, b=60)"
        )
    );
    // The last one of the same name counts.
    let mut other = entry("./a", FILE);
    other.set_size(3);
    let image = write(&[file, (other, b"abc")]).unwrap();
    assert_eq!(image.tree(false)[&b"/a"[..]].size, 3);
}

#[test]
fn paths() {
    for (path, clean) in [
        ("", ""),
        (".", ""),
        ("..", ""),
        ("/", ""),
        ("../../.", ""),
        ("..//.././", ""),
        ("./a/b", "a/b"),
        ("/a//b/", "a/b"),
        ("a/./b/.", "a/b"),
        ("a/b/../c", "a/c"),
        ("a/../../b", "b"),
        ("a/../b/../../c", "c"),
        (".a/..b/...", ".a/..b/..."),
        // Not what it means, but what the library makes of it
        ("a/b/..", "a/b"),
    ] {
        assert_eq!(clean_path(path.as_bytes()), clean.as_bytes(), "{path}");
    }
}

#[test]
fn identifiers() {
    for (name, id) in [
        ("a", "A"),
        ("README.txt", "README.TXT"),
        ("longfilename.html", "LONGFILE.HTM"),
        (".profile", "_PROFILE"),
        (".a.b", "_A.B"),
        ("a.b.c", "A_B.C"),
        ("a.", "A."),
        ("\u{e9}~", "___"),
    ] {
        let id_ = Identifier::iso9660(name.as_bytes());
        assert_eq!(String::from_utf8_lossy(&id_.bytes), id, "{name}");
    }

    // The order is that of the standard. Those with a dot at the end are the same as without, since all get one.
    let names = [
        "b",
        "a.c",
        "A",
        "longfilename1",
        "longfilename2",
        "a",
        "a.",
        "a_",
        "longfilename3",
    ];
    let mut ids = names.map(|n| Identifier::iso9660(n.as_bytes()));
    let mut all: Vec<_> = ids.iter_mut().collect();
    let order = make_unique(&mut all, false).unwrap();
    let order = order
        .into_iter()
        .map(|i| String::from_utf8_lossy(&ids[i].bytes).into_owned());
    let expected = [
        "A", "A.C", "A000", "A001.", "A_", "B", "LONGF000", "LONGF001", "LONGFILE",
    ];
    assert_eq!(order.collect::<Vec<_>>(), expected);

    let utf16 = |s: &str| -> Vec<u8> { s.encode_utf16().flat_map(u16::to_be_bytes).collect() };
    let id = |s: &str| {
        let bytes = Identifier::joliet(&utf16(s)).bytes;
        let units = bytes.as_chunks().0.iter().map(|c| u16::from_be_bytes(*c));
        String::from_utf16(&units.collect::<Vec<_>>()).unwrap()
    };
    assert_eq!(id("a:b*c?d\\e;f\n.g"), "a_b_c_d_e_f_.g");
    assert_eq!(id(&"x".repeat(70)), "x".repeat(64));
    // Numbers replace the end of a name that is as long as it can be, but not its extension.
    let long = "x".repeat(60) + ".txt";
    let mut ids = [long.clone() + "1", long].map(|n| Identifier::joliet(&utf16(&n)));
    let mut all: Vec<_> = ids.iter_mut().collect();
    make_unique(&mut all, true).unwrap();
    assert_eq!(ids[1].bytes, utf16(&("x".repeat(57) + "000.txt")));
}

/// 46656 files can have the same name besides the first one, unless that has a number already, such as "ILE".
#[test]
fn too_many_of_the_same() {
    let mut ids = vec![Identifier::iso9660(b"names"); 46657];
    let mut all: Vec<_> = ids.iter_mut().collect();
    assert_eq!(make_unique(&mut all, false).map(|l| l.len()), Some(46657));
    let mut ids = vec![Identifier::iso9660(b"names"); 46658];
    let mut all: Vec<_> = ids.iter_mut().collect();
    assert_eq!(make_unique(&mut all, false), None);
}

/// One entry for each line: its type, its name, and behind a tab where a link points, or contents
#[test]
#[ignore = "takes long"]
fn fuzz_image() {
    let deep = "da\ndA/a.b.c\nda/b/c/d/e/f/g/h\nfa/b/c/d/e/f/g/h/i/j/k/l/m/n/o\t123\ndrr_moved";
    let names =
        "fREADME.text\tabc\nfreadme.tex\nd.\nd../x//./y/../z\nl\u{e9}\t/../a/./b\np??\nf\u{1F600}.";
    let long = format!(
        "l{}\t{}\nf{}",
        "x".repeat(250),
        "ab/../".repeat(200),
        "\u{65e5}".repeat(80)
    );
    fuzz_harness::Target::without_corpus("fuzz-image")
        .seeds([deep, names, &long].map(|s| s.as_bytes().to_vec()))
        .words([
            "rr_moved",
            "/a/b/c/d/e/f/g/h",
            "../",
            "/./",
            "\td",
            ".",
            "\nf",
            "\nd",
            "\nl",
        ])
        .run(|data| {
            let entries = data.split(|c| *c == b'\n').take(2000).filter_map(|line| {
                let (kind, rest) = line.split_first()?;
                let (path, contents) = match rest.iter().position(|c| *c == b'\t') {
                    Some(i) => (&rest[..i], &rest[i + 1..]),
                    None => (rest, &b""[..]),
                };
                let mut e = Entry::new();
                e.pathname = Some(path.to_vec());
                e.mode = match kind {
                    b'd' => DIR,
                    b'l' => libc::S_IFLNK,
                    b'p' => libc::S_IFIFO,
                    b'h' => 0,
                    _ => FILE,
                };
                e.set_size(contents.len() as i64);
                if e.filetype() == libc::S_IFLNK {
                    e.set_symlink(contents);
                }
                Some((e, contents))
            });
            let entries: Vec<_> = entries.collect();
            // The first entry that is wrong would be the end of most.
            let is_right = |l: &[(Entry, &[u8])]| write(l).is_ok();
            let mut l = Vec::new();
            for e in entries.into_iter().take(60) {
                l.push(e);
                if !is_right(&l) {
                    l.pop();
                }
            }
            let image = write(&l).unwrap();
            let paths = l
                .iter()
                .map(|(e, _)| clean_path(until_nul(e.pathname.as_deref().unwrap())));
            let mut paths: Vec<_> = paths.filter(|p| !p.is_empty()).collect();
            paths.sort();
            paths.dedup();
            let tree = image.tree(false);
            for path in paths {
                assert!(tree.contains_key(&[b"/", &path[..]].concat()), "{path:?}");
            }
            image.tree(true);
        });
}
