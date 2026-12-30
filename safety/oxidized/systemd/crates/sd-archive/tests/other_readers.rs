//! What others make of our 7z archives and ISO 9660 images. `$ARCHIVE_READERS` has the directories of 7zz, bsdtar and xorriso, with
//! colons in between.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::os::fd::AsFd;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use sd_archive::{ArchiveFormat, Entry};

#[derive(Debug, PartialEq, Eq)]
enum Content {
    Directory,
    File(Vec<u8>),
    Link(String),
}

type Tree = BTreeMap<String, Content>;

fn tree() -> Tree {
    let mut tree = Tree::new();
    let mut directory = String::new();
    for i in 1..12 {
        directory += &format!("/level{i}");
        tree.insert(directory.clone(), Content::Directory);
        let file = Content::File(format!("in level {i}").into_bytes());
        tree.insert(format!("{directory}/a file.text"), file);
    }
    for size in [0, 1, 2047, 2048, 2049, 3_000_000] {
        let data: Vec<u8> = (0..size).map(|i| (i % 251) as u8).collect();
        tree.insert(format!("/size{size}"), Content::File(data));
    }
    for name in [
        "samename.first",
        "samename.fifth",
        "SAMENAME.FI",
        ".hidden",
        "\u{e9}\u{65e5}",
        "a.b.c",
        "dot",
    ] {
        tree.insert(format!("/{name}"), Content::File(name.into()));
    }
    tree.insert(format!("/{}", "x".repeat(60)), Content::Directory);
    tree.insert("/link".into(), Content::Link("level1/level2".into()));
    // Those that end where a field does, too
    for n in [30, 31, 32, 60, 61, 100] {
        let target = "./dir/../".repeat(n) + "dot";
        tree.insert(format!("/link{n}"), Content::Link(target));
    }
    tree
}

fn write(tree: &Tree, path: &Path) {
    let out = File::create(path).unwrap();
    let format = ArchiveFormat::new(path.to_str()).unwrap();
    let mut w = format.open(out.as_fd()).unwrap();
    for (name, content) in tree {
        let mut e = Entry::new();
        e.pathname = Some(format!(".{name}").into_bytes());
        e.mtime = Some((1_700_000_000, 0));
        e.set_perm(0o755);
        e.set_filetype(match content {
            Content::Directory => libc::S_IFDIR,
            Content::File(_) => libc::S_IFREG,
            Content::Link(_) => libc::S_IFLNK,
        });
        match content {
            Content::File(data) => e.set_size(data.len() as i64),
            Content::Link(target) => e.set_symlink(target.as_bytes()),
            Content::Directory => {}
        }
        w.write_header(&e).unwrap();
        if let Content::File(data) = content {
            w.write_data(data).unwrap();
        }
    }
    w.finish().unwrap();
}

fn read(root: &Path) -> Tree {
    let mut tree = Tree::new();
    let mut todo = vec![root.to_owned()];
    while let Some(dir) = todo.pop() {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let type_ = path.symlink_metadata().unwrap().file_type();
            let content = if type_.is_dir() {
                todo.push(path.clone());
                Content::Directory
            } else if type_.is_symlink() {
                Content::Link(fs::read_link(&path).unwrap().to_str().unwrap().into())
            } else {
                Content::File(fs::read(&path).unwrap())
            };
            let name = path.strip_prefix(root).unwrap().to_str().unwrap();
            tree.insert(format!("/{name}"), content);
        }
    }
    tree
}

fn check(found: &Tree, expected: &Tree, by: &str) {
    let mut wrong = String::new();
    for name in found.keys().chain(expected.keys()) {
        let [f, e] = [found, expected].map(|t| t.get(name));
        // Others may show where the directories are that were too deep.
        if f != e && !name.starts_with("/rr_moved") {
            let short =
                |c: Option<&Content>| format!("{c:?}").chars().take(200).collect::<String>();
            wrong += &format!("{name}: {}, not {}\n", short(f), short(e));
        }
    }
    assert!(wrong.is_empty(), "{by}:\n{wrong}");
}

/// A directory of its own that goes away
struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("{name}-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        // Images have directories that nobody can write to.
        let _ = Command::new("chmod")
            .args(["-R", "u+w"])
            .arg(&self.0)
            .status();
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn run(program: &str, args: &[&str]) {
    let path = std::env::var("ARCHIVE_READERS").expect("$ARCHIVE_READERS is not set");
    let program = path
        .split(':')
        .map(|d| Path::new(d).join(program))
        .find(|p| p.exists())
        .unwrap_or_else(|| panic!("no {program} in $ARCHIVE_READERS"));
    let output = Command::new(&program)
        .args(args)
        .env("LC_ALL", "C.UTF-8")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&output.stderr).into_owned();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "{program:?} {args:?}: {text}{stdout}"
    );
}

fn setlocale() {
    // SAFETY: a string, and no other thread cares for it.
    let r = unsafe { libc::setlocale(libc::LC_ALL, c"C.UTF-8".as_ptr()) };
    assert!(!r.is_null());
}

#[test]
#[ignore = "needs $ARCHIVE_READERS"]
fn seven_zip() {
    setlocale();
    let dir = Dir::new("seven-zip");
    let archive = dir.0.join("x.7z");
    write(&tree(), &archive);
    let archive = archive.to_str().unwrap();
    run("7zz", &["t", archive]);
    for program in ["7zz", "bsdtar"] {
        let out = dir.0.join(program);
        fs::create_dir(&out).unwrap();
        let out_ = out.to_str().unwrap();
        match program {
            // Links that go up are dangerous, says 7zz.
            "7zz" => run(program, &["x", "-snld20", &format!("-o{out_}"), archive]),
            _ => run(program, &["-xf", archive, "-C", out_]),
        }
        check(&read(&out), &tree(), program);
    }
}

#[test]
#[ignore = "needs $ARCHIVE_READERS"]
fn iso9660() {
    setlocale();
    let dir = Dir::new("iso9660");
    let image = dir.0.join("x.iso");
    write(&tree(), &image);
    let image = image.to_str().unwrap();
    run("7zz", &["t", image]);
    for program in ["bsdtar", "xorriso"] {
        let out = dir.0.join(program);
        fs::create_dir(&out).unwrap();
        let out_ = out.to_str().unwrap();
        match program {
            "bsdtar" => run(program, &["-xf", image, "-C", out_]),
            _ => run(
                program,
                &["-osirrox", "on", "-indev", image, "-extract", "/", out_],
            ),
        }
        check(&read(&out), &tree(), program);
    }
}

/// Linux knows both kinds of names.
#[test]
#[ignore = "needs root"]
fn mounted() {
    setlocale();
    let dir = Dir::new("mounted");
    let image = dir.0.join("x.iso");
    write(&tree(), &image);
    let out = dir.0.join("mnt");
    fs::create_dir(&out).unwrap();
    for options in ["loop,ro", "loop,ro,norock,iocharset=utf8"] {
        let mut c = Command::new("mount");
        c.args(["-t", "iso9660", "-o", options])
            .args([&image, &out]);
        assert!(c.status().unwrap().success());
        let found = read(&out);
        assert!(Command::new("umount").arg(&out).status().unwrap().success());
        let mut expected = tree();
        if options.contains("norock") {
            // There are no links in Joliet.
            for content in expected.values_mut() {
                if matches!(content, Content::Link(_)) {
                    *content = Content::File(vec![]);
                }
            }
        }
        check(&found, &expected, options);
    }
}
