//! Archives and entries by chance, and damage that gets beyond the checksums.

use crate::New;

pub struct Random(u64);

type Field = std::ops::Range<usize>;
const NUMBERS: [Field; 8] = [
    100..108,
    108..116,
    116..124,
    124..136,
    136..148,
    329..337,
    337..345,
    483..495,
];
const CHECKSUM: Field = 148..156;

const KEYS: &[&str] = &[
    "path",
    "linkpath",
    "size",
    "uid",
    "gid",
    "uname",
    "gname",
    "mtime",
    "atime",
    "ctime",
    "hdrcharset",
    "comment",
    "charset",
    "GNU.sparse",
    "GNU.sparse.",
    "GNU.sparse.numblocks",
    "GNU.sparse.offset",
    "GNU.sparse.numbytes",
    "GNU.sparse.size",
    "GNU.sparse.realsize",
    "GNU.sparse.map",
    "GNU.sparse.major",
    "GNU.sparse.minor",
    "GNU.sparse.name",
    "GNU.sparse.other",
    "LIBARCHIVE.creationtime",
    "LIBARCHIVE.symlinktype",
    "LIBARCHIVE.xattr.user.a",
    "LIBARCHIVE.xattr.%41%4",
    "LIBARCHIVE.xattr.",
    "RHT.security.selinux",
    "SCHILY.acl.access",
    "SCHILY.acl.default",
    "SCHILY.acl.ace",
    "SCHILY.dev",
    "SCHILY.ino",
    "SCHILY.nlink",
    "SCHILY.devmajor",
    "SCHILY.devminor",
    "SCHILY.fflags",
    "SCHILY.realsize",
    "SCHILY.xattr.user.b",
    "SCHILY.xattr.",
    "SCHILY.other",
    "SUN.holesdata",
    "x",
    "size\0x",
];

const VALUES: &[&str] = &[
    "",
    "0",
    "1",
    "10",
    "512",
    "1024",
    "-1",
    " 5",
    "99999999999999999999",
    "9223372036854775807",
    "4294967295",
    "1.5",
    "-2.25",
    "1.0000000009",
    "1.x",
    ".5",
    "abc",
    "a/b/c",
    "dir/",
    "./x",
    "../x",
    "/x",
    "e\u{301}",
    "\u{e9}",
    "日本",
    "\u{304b}\u{3099}",
    "BINARY",
    "ISO-IR 10646 2000 UTF-8",
    "file",
    "dir",
    "0,512",
    "0,1,2,3",
    "0,512,1024,512",
    "1,2,3",
    "0,,1",
    "4,1,2,1",
    " 0 512 1024",
    " 512",
    " 0 5 3",
    "512 0",
    "user::rwx,group::r-x,other::r--,user:lisa:rwx:502,mask::rwx",
    "u:5:rwx",
    "user::rwx,group::rx,other:rz",
    "default:user:7:rw-",
    "defaultuser::rwx\ngroup:x:r:3",
    "d:g:12:x",
    "mask:rw,#x\nother:r",
    "owner@:rwxp::allow,user:1:r:f:deny:1",
    "everyone@:r-----a-R-c--s:-------:allow",
    "group:99999999999:r",
    "u:\u{e9}:r",
    " ",
    ",",
    "nodump,atime,sappnd",
    "compress nocow\tx",
    "YWJj",
    "YW=J",
    "Zm9v\nYmFy",
    "x=y=z",
    "a\0b",
];

/// Lines that a tar may have in front of a sparse file.
const MAPS: &[&str] = &[
    "1\n0\n10\n",
    "2\n0\n512\n1024\n512\n",
    "0\n",
    "#x\n1\n5\n5\n",
    "2\n0\n5\n5\n5\n",
    "3\n0\n1\n2\n1\n600\n0\n",
    "x\n",
    "1\n0\n",
    "1\n99999999999999999999\n1\n",
    "",
];

impl Random {
    pub fn new(seed: u64) -> Self {
        Self(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
    }

    pub fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) as usize % n
    }

    fn pick<T: Copy>(&mut self, from: &[T]) -> T {
        from[self.below(from.len())]
    }

    fn chance(&mut self, one_in: usize) -> bool {
        self.below(one_in) == 0
    }

    fn bytes(&mut self, max: usize) -> Vec<u8> {
        let n = self.below(max + 1);
        (0..n).map(|_| self.below(256) as u8).collect()
    }

    /// With a sum that is right, or right for signed bytes.
    fn sum(&mut self, h: &mut [u8]) {
        h[CHECKSUM].fill(b' ');
        let signed = self.chance(20);
        let value = |b: &u8| {
            if signed {
                i32::from(*b as i8)
            } else {
                i32::from(*b)
            }
        };
        let sum: i32 = h.iter().map(value).sum();
        let text = match self.below(3) {
            0 => format!("{sum:06o}\0 "),
            1 => format!("{sum:07o}\0"),
            _ => format!("{sum:>6o}  "),
        };
        h[CHECKSUM].copy_from_slice(&text.as_bytes()[..8]);
    }

    fn number(&mut self, field: &mut [u8]) {
        let n = field.len();
        match self.below(12) {
            0 => field.fill(0),
            1 => field.fill(b' '),
            2 => (0..n).for_each(|i| field[i] = self.below(256) as u8),
            // Binary, positive or negative
            3 | 4 => {
                let v = i128::from(self.pick(&[
                    0i64,
                    1,
                    512,
                    -1,
                    1 << 33,
                    i64::MAX,
                    i64::MIN,
                    1 << 60,
                ]));
                field.copy_from_slice(&v.to_be_bytes()[16 - n..]);
                field[0] |= 0x80;
            }
            5 => field[self.below(n)] = self.pick(b"89 -x\0"),
            k => {
                let v = self.pick(&[0u64, 1, 5, 512, 1000, 0o644, 0o100755, 0o777_7777, 70000]);
                let w = n - 1;
                let text = if k == 6 {
                    format!("{v:>w$o} ")
                } else {
                    format!("{v:0w$o}\0")
                };
                field.copy_from_slice(&text.as_bytes()[..n]);
            }
        }
    }

    /// Changes some of it. The records of tar mostly stay valid, else nobody would look at them.
    pub fn damage(&mut self, data: &[u8]) -> Vec<u8> {
        let mut data = data.to_vec();
        for _ in 0..=self.below(4) {
            if data.is_empty() {
                return data;
            }
            let records = data.len() / 512;
            // Most of it is at the front.
            let among = 1 << self.below(16);
            let record = self.below(records.clamp(1, among));
            let at = record * 512;
            match self.below(10) {
                0 => {
                    let i = self.below(data.len());
                    data[i] = self.below(256) as u8;
                }
                1 => data.truncate(self.below(data.len() + 1)),
                2 if records > 0 => {
                    let from = self.below(records) * 512;
                    let copy = data[from..from + 512].to_vec();
                    data.splice(at..at, copy);
                }
                3 if records > 0 => {
                    data.drain(at..at + 512);
                }
                _ if records > 0 => {
                    let h = &mut data[at..at + 512];
                    match self.below(8) {
                        0 => h[156] = self.pick(b"\x0001234567SLKVXxgAMND?"),
                        1 => h[257..265].copy_from_slice(self.pick(&[
                            b"ustar\x0000",
                            b"ustar  \0",
                            b"\0\0\0\0\0\0\0\0",
                            b"ustarxyz",
                        ])),
                        2 => h[self.below(512)] = self.below(256) as u8,
                        3 => {
                            let i = self.below(512);
                            h[i] = self.pick(b"0123456789 =\n,:/.\0");
                        }
                        4 => h[482] = self.below(2) as u8,
                        5 => h[self.pick(&[0, 156, 157, 345, 386, 483])] = self.pick(b"\0a/0"),
                        _ => {
                            let field = NUMBERS[self.below(NUMBERS.len())].clone();
                            self.number(&mut h[field]);
                        }
                    }
                    if !self.chance(10) {
                        self.sum(&mut data[at..at + 512]);
                    }
                }
                _ => {}
            }
        }
        data
    }

    fn header(&mut self, name: &[u8], kind: u8, size: usize) -> Vec<u8> {
        let mut h = vec![0; 512];
        let n = name.len().min(100);
        h[..n].copy_from_slice(&name[..n]);
        for field in NUMBERS.into_iter().take(7) {
            if self.chance(8) {
                self.number(&mut h[field]);
            } else {
                let w = field.len() - 1;
                h[field].copy_from_slice(format!("{:0w$o}\0", 0o644).as_bytes());
            }
        }
        if !self.chance(20) {
            h[124..136].copy_from_slice(format!("{size:011o} ").as_bytes());
        }
        h[156] = kind;
        if self.chance(3) {
            h[157..160].copy_from_slice(b"l/k");
        }
        let gnu = self.chance(3);
        if gnu {
            h[257..265].copy_from_slice(b"ustar  \0");
            h[345..].fill(0);
            if self.chance(4) {
                for i in 0..self.below(5) {
                    let entry = format!("{:011o}\0{:011o}\0", i * 1024, 512);
                    h[386 + i * 24..410 + i * 24].copy_from_slice(entry.as_bytes());
                }
                let real = self.below(8) * 512;
                h[483..495].copy_from_slice(format!("{real:011o}\0").as_bytes());
                h[482] = u8::from(self.chance(4));
            }
        } else if !self.chance(8) {
            h[257..265].copy_from_slice(b"ustar\x0000");
            if self.chance(6) {
                h[345..350].copy_from_slice(b"pre/x");
            }
        }
        if !self.chance(40) {
            self.sum(&mut h);
        }
        h
    }

    fn value(&mut self) -> Vec<u8> {
        match self.below(12) {
            0 => self.bytes(40),
            1 => vec![self.pick(b"a1,"); self.below(700)],
            2 => format!("{}", self.below(5000)).into_bytes(),
            _ => self.pick(VALUES).as_bytes().to_vec(),
        }
    }

    fn records(&mut self) -> Vec<u8> {
        let mut out = Vec::new();
        for _ in 0..=self.below(5) {
            let key = self.pick(KEYS);
            let value = self.value();
            let mut n = key.len() + value.len() + 3;
            n += (n + n.to_string().len()).to_string().len();
            if self.chance(30) {
                n = self.below(200);
            }
            out.extend(format!("{n} {key}=").bytes());
            out.extend(value);
            out.push(if self.chance(50) { b'x' } else { b'\n' });
        }
        out
    }

    fn put(&mut self, out: &mut Vec<u8>, name: &[u8], kind: u8, body: &[u8]) {
        out.extend(self.header(name, kind, body.len()));
        out.extend(body);
        if !self.chance(50) {
            out.resize(out.len().next_multiple_of(512), 0);
        }
    }

    /// A few entries with all kinds of headers in front.
    pub fn tar(&mut self) -> Vec<u8> {
        let mut out = Vec::new();
        for _ in 0..=self.below(4) {
            for _ in 0..self.below(3) {
                let kind = self.pick(b"xxxxxxgLKVAX");
                let body = match kind {
                    b'x' | b'X' | b'g' => self.records(),
                    b'A' => {
                        let text = self.pick(VALUES);
                        let type_ = self.pick(&["1000004", "3000004", "2000004", "100000000", "x"]);
                        format!("{type_}\0{text}\0").into_bytes()
                    }
                    _ => self.value(),
                };
                self.put(&mut out, b"extension", kind, &body);
            }
            let name = self.value();
            let kind = self.pick(b"000000S\x00123456DMN7");
            let mut body = Vec::new();
            if self.chance(4) {
                body.extend(self.pick(MAPS).bytes());
                body.resize(512, 0);
            }
            body.extend(self.bytes(1500));
            self.put(&mut out, &name, kind, &body);
        }
        if !self.chance(5) {
            out.resize(out.len() + 1024, 0);
        }
        out
    }

    pub fn cpio(&mut self) -> Vec<u8> {
        let mut out = Vec::new();
        let format = self.below(5);
        let n = self.below(6);
        for i in 0..=n {
            let last = i == n && !self.chance(10);
            let name = if last {
                b"TRAILER!!!".to_vec()
            } else {
                self.value()
            };
            let body = if last { Vec::new() } else { self.bytes(300) };
            let mode = self.pick(&[0o100644, 0o100644, 0o40755, 0o120777, 0o20600, 0]);
            let (ino, nlink) = (self.below(3), self.below(3));
            let (size, name_size) = (body.len(), name.len() + 1);
            if self.chance(15) {
                out.extend(self.bytes(20));
            }
            match format {
                0 => {
                    let magic = self.pick(&["070701", "070702"]);
                    let fields = [ino, mode, 5, 6, nlink, 7, size, 8, 9, 10, 11, name_size, 0];
                    out.extend(magic.bytes());
                    out.extend(fields.iter().flat_map(|f| format!("{f:08x}").into_bytes()));
                    out.extend(&name);
                    out.push(0);
                    out.resize(out.len() + (4 - (110 + name_size) % 4) % 4, 0);
                    out.extend(&body);
                    out.resize(out.len() + (4 - size % 4) % 4, 0);
                }
                1 => {
                    out.extend(
                        format!(
                            "070707{:06o}{ino:06o}{mode:06o}{:06o}{:06o}{nlink:06o}{:06o}{:011o}",
                            1, 2, 3, 4, 5
                        )
                        .bytes(),
                    );
                    out.extend(format!("{name_size:06o}{size:011o}").bytes());
                    out.extend(&name);
                    out.push(0);
                    out.extend(&body);
                }
                2 => {
                    out.extend(format!("070727{:08x}{ino:016x}m{mode:06o}{:08x}{:08x}{nlink:08x}{:08x}{:016x}n", 1, 2, 3, 4, 5).bytes());
                    out.extend(format!("{name_size:04x}{:04x}{:04x}s{size:016x}:", 0, 0).bytes());
                    out.extend(&name);
                    out.push(0);
                    out.extend(&body);
                }
                f => {
                    let words = [
                        0o70707, 1, ino, mode, 5, 6, nlink, 7, 0, 8, name_size, 0, size,
                    ];
                    let words = words.map(|w| w as u16);
                    out.extend(words.iter().flat_map(|w| {
                        if f == 3 {
                            w.to_be_bytes()
                        } else {
                            w.to_le_bytes()
                        }
                    }));
                    out.extend(&name);
                    out.push(0);
                    out.resize(out.len().next_multiple_of(2), 0);
                    out.extend(&body);
                    out.resize(out.len().next_multiple_of(2), 0);
                }
            }
        }
        if self.chance(4) && !out.is_empty() {
            let i = self.below(out.len());
            out[i] = self.pick(b"0127x\0");
        }
        out
    }

    fn name(&mut self) -> Vec<u8> {
        let mut s = String::from("./");
        let max = self.pick(&[1, 1, 2, 5, 20]);
        for _ in 0..max {
            s += match self.below(24) {
                0 => "\u{e9}",
                1 => "e\u{301}",
                2 => "日本",
                3 => " ",
                4 => "\n",
                _ => "",
            };
            s += &"abc".repeat(self.pick(&[1, 1, 2, 5, 11, 32, 33, 34]));
            s.push('/');
        }
        s.truncate(s.len() - 1);
        s.into_bytes()
    }

    /// A tree with names that become the same ones, and with many levels. None ends with a dot, not even when it is cut:
    /// for libarchive it is less than the same name without it, and that is less than it as well, so its order depends on chance.
    pub fn image_entries(&mut self) -> Vec<New> {
        const NAMES: [&str; 28] = [
            "a",
            "A",
            "b",
            "c",
            "d",
            "_",
            ".a",
            ".A.b",
            "a.b",
            "a.c",
            "a.B",
            "a.txt",
            "a.text",
            "a.b.c",
            "a b",
            "a:b",
            "a?b",
            "e\u{301}",
            "\u{e9}",
            "日本",
            "\u{1F600}",
            "longfilename1.txt",
            "longfilename2.txt",
            "longfilename",
            "longfilename2",
            "rr_moved",
            "abcdefgh.xyz",
            "x-1.tar.gz",
        ];
        let mut directories = vec![String::from(".")];
        let mut l = vec![New {
            pathname: b".".to_vec(),
            mode: 0o40755,
            ..New::default()
        }];
        let n = self.pick(&[3, 10, 40, 150]);
        let is_deep = self.chance(3);
        for _ in 0..self.below(n) {
            let at = if is_deep && !self.chance(4) {
                directories.len() - 1
            } else {
                self.below(directories.len())
            };
            let mut name = self.pick(&NAMES).to_owned();
            match self.below(40) {
                0 => name = name.repeat(self.below(120) + 1),
                // With 63 they would be cut behind the dot.
                1 => {
                    let n = self.pick(&[60, 61, 62, 64, 65]);
                    name = "x".repeat(n) + self.pick(&["", ".b", ".bcde"]);
                }
                2 => name = "日".repeat(60 + self.below(8)) + &name,
                3..10 => name = format!("{name}{}", self.below(100)),
                _ => {}
            }
            let slash = self.pick(&["/", "/", "/", "/", "//", "/./", "/x/../"]);
            let path = format!("{}{slash}{name}", directories[at]);
            let kind = self.pick(&[
                0o100000, 0o100000, 0o40000, 0o40000, 0o40000, 0o120000, 0o20000, 0o60000, 0o10000,
            ]);
            let mut e = New {
                pathname: path.clone().into_bytes(),
                mode: kind | self.below(0o10000) as u32,
                uid: self.pick(&[0, 1000, 0xFFFF_FFFE]),
                gid: self.pick(&[0, 100, 0xFFFF_FFFE]),
                mtime: (self.pick(&[0, -1, 1_700_000_000, 0x1_FFFF_FFFF]), 5),
                ctime: (self.pick(&[0, 1_700_000_000]), 0),
                ..New::default()
            };
            match kind {
                0o40000 => directories.push(path),
                0o120000 => {
                    let target = (0..self.pick(&[1, 2, 5, 60])).map(|_| {
                        let part = self.pick(&[
                            "/",
                            "/",
                            "..",
                            "../",
                            ".",
                            "./",
                            "a",
                            "bc",
                            ".b",
                            "...",
                            "日本",
                            "0123456789",
                            "//",
                        ]);
                        part.repeat(self.pick(&[1, 1, 1, 3, 30]))
                    });
                    let target: String = target.collect();
                    e.symlink = Some(target.chars().take(1300).collect::<String>().into_bytes());
                }
                0o20000 | 0o60000 => {
                    let n = [0, 1, 8, 262143, 0xFFFFF];
                    e.rdev = Some((self.pick(&n), self.pick(&n)));
                }
                0o100000 => {
                    let n = self.pick(&[0, 1, 2047, 2048, 2049, 9000]);
                    e.size = Some(n as i64);
                    e.data = vec![self.below(256) as u8; self.pick(&[n, n, n, n / 2, 0, n + 1])];
                }
                _ => {}
            }
            if self.chance(30) {
                e = New {
                    hardlink: Some(b"a".to_vec()),
                    pathname: e.pathname,
                    ..New::default()
                };
                directories.retain(|d| d.as_bytes() != e.pathname);
            }
            l.push(e);
        }
        // Then some of the directories have no entry.
        if self.chance(10) {
            let start = self.below(l.len());
            l.rotate_left(start);
        }
        l
    }

    /// What systemd has from a file system.
    pub fn entries(&mut self) -> Vec<New> {
        let mut l = vec![New {
            pathname: b".".to_vec(),
            mode: 0o40755,
            ..New::default()
        }];
        for _ in 0..self.below(5) {
            let kind = self.pick(&[
                0o100000, 0o100000, 0o100000, 0o40000, 0o120000, 0o20000, 0o60000,
            ]);
            let mut e = New {
                pathname: self.name(),
                mode: kind | self.below(0o10000) as u32,
                uid: self.pick(&[
                    0,
                    1000,
                    65534,
                    262143,
                    262144,
                    0x7FFF_FFFF,
                    0x8000_0000,
                    0xFFFF_FFFE,
                ]),
                gid: self.pick(&[0, 100, 2097151, 2097152, 16777216, 0xFFFF_FFFE]),
                mtime: (
                    self.pick(&[
                        0,
                        1,
                        1_700_000_000,
                        -1,
                        0x7FFF_FFFF,
                        0x1_FFFF_FFFE,
                        0x1_FFFF_FFFF,
                        0x2_0000_0000,
                    ]),
                    self.pick(&[0, 1, 500_000_000, 999_999_999, 123_456_000]),
                ),
                ctime: (self.pick(&[0, 1_700_000_000]), self.pick(&[0, 10])),
                ..New::default()
            };
            if self.chance(10) {
                e = New {
                    pathname: e.pathname,
                    hardlink: Some(self.name()),
                    ..New::default()
                };
                l.push(e);
                continue;
            }
            match kind {
                0o120000 => {
                    e.mode = kind;
                    e.symlink = Some(self.name());
                }
                0o20000 | 0o60000 => {
                    let n = [0, 1, 8, 262143, 262144, 0xFFFFF];
                    e.rdev = Some((self.pick(&n), self.pick(&n)));
                }
                0o100000 => self.contents(&mut e),
                _ => {}
            }
            if self.chance(4) {
                e.fflags = self.pick(&[
                    0x40,
                    0x80,
                    0x8,
                    0x1_0000,
                    0x80_0000,
                    0x2000_0000,
                    0x2081_00C8,
                ]);
            }
            for i in 0..self.below(3) * self.below(2) {
                let name = self.pick(&[
                    "user.a",
                    "security.capability",
                    "user.x=%y",
                    "user.\u{e9}",
                    "trusted.b c",
                ]);
                e.xattrs
                    .push((format!("{name}{i}").into_bytes(), self.bytes(80)));
            }
            if self.chance(4) && kind != 0o120000 {
                for is_default in [false, true] {
                    if self.chance(2) {
                        let id = |r: &mut Self| r.pick(&[0, 5, 1000, 0x7FFF_FFFF, 0x8000_0000]);
                        for tag in [10002, 10001, 10001, 10004, 10003, 10005, 10006] {
                            let id = if matches!(tag, 10001 | 10003) {
                                id(self)
                            } else {
                                u32::MAX
                            };
                            e.acl.push((is_default, tag, self.below(8) as u8, id));
                        }
                    }
                }
            }
            l.push(e);
        }
        l
    }

    fn contents(&mut self, e: &mut New) {
        let size = self.pick(&[0, 1, 511, 512, 513, 5000, 70000]);
        e.size = Some(size as i64);
        e.data = (0..size).map(|i| (i % 251) as u8).collect();
        if self.chance(4) && size > 0 {
            // Parts with data in order, some of which touch each other.
            let mut at = 0;
            while at < size {
                let start = at + self.below(size - at + 1);
                let end = start + self.below(size - start + 1);
                e.sparse.push((start as i64, (end - start) as i64));
                e.data[at..start].fill(0);
                at = end + self.below(2) * 100;
            }
        }
        if self.chance(20) {
            // It was longer when its size was read, or shorter.
            // libarchive forgets the list of parts if nothing at all comes.
            let n = self
                .below(2 * size + 1)
                .max(usize::from(!e.sparse.is_empty()));
            e.data.resize(n, 7);
        }
    }
}
