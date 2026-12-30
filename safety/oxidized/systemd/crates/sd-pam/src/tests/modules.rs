//! Runs the modules of Linux-PAM and ours with the same files, each time in a process of its own, and compares what has become of it.

use std::fmt::Write as _;
use std::io::Read;
use std::os::fd::FromRawFd;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;

use nix::mount::{MsFlags, mount};

use super::oracle::*;
use super::*;

/// The state of this process that a module can change.
fn state() -> String {
    // SAFETY: plain calls, and room for each limit.
    unsafe {
        let mask = libc::umask(0);
        libc::umask(mask);
        let mut s = format!(
            "umask {mask:o}, priority {}",
            libc::getpriority(libc::PRIO_PROCESS, 0)
        );
        write!(
            s,
            ", no new privileges {}",
            libc::prctl(libc::PR_GET_NO_NEW_PRIVS, 0, 0, 0, 0)
        )
        .unwrap();
        for i in 0..16 {
            let mut l = std::mem::zeroed();
            libc::getrlimit(i, &raw mut l);
            write!(s, "\n{i}: {} {}", l.rlim_cur, l.rlim_max).unwrap();
        }
        s
    }
}

/// What is in /home.
fn tree(d: &Path, s: &mut String) {
    let mut names: Vec<_> = std::fs::read_dir(d)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    names.sort();
    for p in names {
        let m = std::fs::symlink_metadata(&p).unwrap();
        let link = std::fs::read_link(&p).unwrap_or_default();
        let (mode, uid, gid) = (m.mode(), m.uid(), m.gid());
        writeln!(s, "{} {mode:o} {uid} {gid} {}", p.display(), link.display()).unwrap();
        if m.is_dir() {
            tree(&p, s);
        } else if m.is_file() {
            writeln!(s, "{:?}", std::fs::read_to_string(&p).unwrap()).unwrap();
        }
    }
}

/// Runs the function in a child, and returns what it returns, how the child looks afterwards, and what is in /home.
fn in_child(f: impl FnOnce() -> Trace) -> (String, Vec<(c_int, String)>) {
    let mut pipe = [0; 2];
    // SAFETY: room for two descriptors, which nobody else has.
    let mut reader = unsafe {
        assert_eq!(libc::pipe(pipe.as_mut_ptr()), 0);
        std::fs::File::from_raw_fd(pipe[0])
    };
    // SAFETY: the child only uses what belongs to this thread.
    let pid = unsafe { libc::fork() };
    if pid == 0 {
        let (trace, logged) = f();
        let mut s = trace.join("\n") + "\n" + &state();
        for (priority, line) in logged {
            write!(s, "\0{priority} {line}").unwrap();
        }
        // SAFETY: the descriptor is only used here. No destructor of the parent runs.
        unsafe {
            std::io::Write::write_all(&mut std::fs::File::from_raw_fd(pipe[1]), s.as_bytes())
                .unwrap();
            libc::_exit(0);
        }
    }
    let mut s = String::new();
    // SAFETY: the end of the child.
    unsafe { libc::close(pipe[1]) };
    reader.read_to_string(&mut s).unwrap();
    let mut status = 0;
    // SAFETY: our child, and room for its status.
    unsafe { libc::waitpid(pid, &raw mut status, 0) };
    assert_eq!(status, 0, "{s}");
    let mut parts = s.split('\0');
    let mut result = parts.next().unwrap().to_owned() + "\n";
    let logged = parts
        .map(|l| l.split_once(' ').unwrap())
        .map(|(p, l)| (p.parse().unwrap(), l.to_owned()))
        .collect();
    tree(Path::new("/home"), &mut result);
    for e in std::fs::read_dir("/home").unwrap() {
        let p = e.unwrap().path();
        let _ = std::fs::remove_dir_all(&p).or_else(|_| std::fs::remove_file(&p));
    }
    (result, logged)
}

fn some(r: &mut Random, n: usize, mut f: impl FnMut(&mut Random) -> String) -> String {
    (0..r.below(n + 1)).map(|_| f(r)).collect()
}

fn write(path: &str, contents: &str) {
    std::fs::create_dir_all(Path::new(path).parent().unwrap()).unwrap();
    std::fs::write(path, contents).unwrap();
}

const USERS: [&str; 5] = ["root", "user", "toor", "a", "nobody"];

fn accounts(r: &mut Random) {
    let gecos = |r: &mut Random| {
        let fields = [
            "A user",
            "umask=027",
            "UMASK=0777",
            "pri=3",
            "Pri=0",
            "ulimit=100",
            "umask=9",
            "pri=",
            "ulimit=-1",
            "pri=5x",
            "umask= 022",
            "ulimit=99999999999999999999",
            "umask=-2",
            "",
        ];
        let mut s: Vec<&str> = Vec::new();
        while !r.one_in(3) {
            s.push(r.pick(&fields));
        }
        s.join(",")
    };
    let password = |r: &mut Random, name: &str| match r.below(6) {
        0 => String::new(),
        1 => format!("##{name}"),
        2 => "*".to_owned(),
        _ => "x".to_owned(),
    };
    let homes = [
        "/home/x",
        "/home/deep/er/x",
        "/etc",
        "relative",
        "/home",
        "/home/x/",
        "/",
        "",
    ];
    let mut passwd = String::new();
    let ids = [
        ("root", 0, 0),
        ("user", 77, 10),
        ("toor", 0, 5),
        ("a", 1, 1),
    ];
    for (name, uid, gid) in ids {
        let home = if r.one_in(3) {
            r.pick(&homes)
        } else {
            homes[r.below(2)]
        };
        writeln!(
            passwd,
            "{name}:{}:{uid}:{gid}:{}:{home}:/bin/sh",
            password(r, name),
            gecos(r)
        )
        .unwrap();
    }
    write("/etc/passwd", &passwd);
    write(
        "/etc/group",
        "root:x:0:a\nwheel:x:10:root\na:x:1:user,root\nuser:x:5:toor\nbig:x:2000:a,user\n",
    );

    // SAFETY: a plain call.
    let today = unsafe { libc::time(std::ptr::null_mut()) } / 86400;
    let mut shadow = String::new();
    for name in ["root", "user", "toor", "a"] {
        if r.one_in(10) {
            continue;
        }
        write!(shadow, "{name}:!").unwrap();
        // Last change, minimum, maximum, warning, inactive, expires.
        for i in 0..6 {
            let n = match (i, r.below(8)) {
                (_, 0) => String::new(),
                (_, 1) => "0".to_owned(),
                (0 | 5, 2) => (today + 1).to_string(),
                (0 | 5, 3) => today.to_string(),
                (0 | 5, n) => (today - n as i64).to_string(),
                (_, 2) => "99999".to_owned(),
                (_, n) => n.to_string(),
            };
            write!(shadow, ":{n}").unwrap();
        }
        shadow += ":\n";
    }
    write("/etc/shadow", &shadow);
}

fn login_defs(r: &mut Random) {
    let values = [
        "022",
        "0077",
        "77",
        "",
        "x",
        "8",
        " 027",
        "-1",
        "0",
        "7777777777777777777777777",
        "0x1f",
    ];
    let hashes = ["SHA512", "yescrypt", "DES", "md5x", "", "gost_yescrypt"];
    let mut s = String::from("# comment\n");
    for (name, values) in [
        ("UMASK", &values[..]),
        ("HOME_MODE", &values),
        ("ENCRYPT_METHOD", &hashes),
    ] {
        if r.one_in(2) {
            writeln!(
                s,
                "{}{name}{}{}",
                r.pick(&["", "", " "]),
                r.pick(&[" ", "\t", "="]),
                r.pick(values)
            )
            .unwrap();
        }
    }
    write("/etc/login.defs", &s);
    write(
        "/etc/default/login",
        if r.one_in(3) { "UMASK=011\n" } else { "" },
    );
}

fn environment(r: &mut Random, settings: &str) {
    let value = |r: &mut Random| {
        let parts = [
            "a",
            "b c",
            "${HOME}",
            "${A}",
            "${B}",
            "@{PAM_USER}",
            "@{HOME}",
            "@{SHELL}",
            "@{PAM_TTY}",
            "@{PAM_RHOST}",
            "@{NOTHING}",
            "$A",
            "@x",
            "${A",
            "\\$",
            "\\@",
            "\\\\",
            "\\n",
            "\\",
            "\"",
            "'",
            "=",
            "\u{e4}",
            "",
        ];
        some(r, 3, |r| r.pick(&parts).to_owned())
    };
    let ends = [
        "\n",
        "\n",
        "\n",
        "\n",
        " # comment\n",
        " \n",
        "\\\n",
        " \\\n",
        "",
    ];
    let line = |r: &mut Random| {
        let name = r.pick(&["A", "B", "C", "PATH", "A=1", "D_1", "\u{e4}"]);
        let mut s = format!("{}{name}", r.pick(&["", "", "", "  ", "\t"]));
        for _ in 0..r.below(3) {
            let key = if r.one_in(12) {
                r.pick(&["Default=", "DEFAULT", "x"])
            } else {
                r.pick(&["DEFAULT=", "OVERRIDE="])
            };
            let v = value(r);
            let quoted = r.one_in(2) || v.contains(' ');
            let quote = if quoted { "\"" } else { "" };
            write!(
                s,
                "{}{key}{quote}{v}{}",
                r.pick(&[" ", " ", "\t", "  "]),
                if r.one_in(20) { "" } else { quote }
            )
            .unwrap();
        }
        s + r.pick(&ends)
    };
    let conf = some(r, 6, line);
    for f in [
        format!("{settings}/pam_env.conf"),
        "/etc/other.conf".into(),
        "/etc/env".into(),
        "/etc/.pam_environment".into(),
    ] {
        let _ = std::fs::remove_file(&f);
        if !r.one_in(5) {
            write(&f, &conf);
        }
    }
    let line = |r: &mut Random| {
        let name = r.pick(&[
            "A",
            "B",
            "C",
            "export A",
            "export  B",
            " D",
            "",
            "x-y",
            "\"A\"",
            "#x",
        ]);
        let v = value(r);
        let quote = if r.one_in(2) {
            r.pick(&["\"", "'"])
        } else {
            ""
        };
        let assignment = if r.one_in(8) { "" } else { "=" };
        format!(
            "{name}{assignment}{quote}{v}{}{}",
            if r.one_in(9) { "" } else { quote },
            r.pick(&ends)
        )
    };
    for f in [
        "/etc/environment".to_owned(),
        format!("{settings}/../environment"),
        "/etc/other.env".into(),
    ] {
        let _ = std::fs::remove_file(&f);
        if !r.one_in(4) {
            write(&f, &some(r, 6, line));
        }
    }
}

fn limits(r: &mut Random, settings: &str) {
    let line = |r: &mut Random| {
        if r.one_in(20) {
            return r
                .pick(&[
                    "# comment\n",
                    "\n",
                    "one\n",
                    "a b c\n",
                    "user -\n",
                    "@wheel -\n",
                    "0:5 -\n",
                    "* -\n",
                    "\u{e4} soft core 1\n",
                    ": - core 1\n",
                ])
                .to_owned();
        }
        let domains = [
            "*", "*", "root", "user", "a", "toor", "@wheel", "@a", "@big", "%", "%wheel", "%big",
            "@:10", "@1:10", "@5:", "%:10", "%1:10", "0:0", ":77", "70:", "1:80", "x:1", "1:x",
            ":", "@none", "@:4711",
        ];
        let items = [
            "core",
            "data",
            "fsize",
            "memlock",
            "nofile",
            "rss",
            "stack",
            "cpu",
            "nproc",
            "as",
            "maxlogins",
            "maxsyslogins",
            "nonewprivs",
            "priority",
            "locks",
            "sigpending",
            "msgqueue",
            "nice",
            "rtprio",
            "rttime",
            "Core",
            "nothing",
        ];
        let values = [
            "0",
            "1",
            "2",
            "3",
            "100",
            "4096",
            "-1",
            "unlimited",
            "infinity",
            "-",
            "x",
            "5x",
            "-5",
            "99999999999999999999",
            "Unlimited",
            "18014398509481984",
            "1 2",
        ];
        let item = r.pick(&items);
        // Nothing works any more with too little of these.
        let value = if matches!(item, "data" | "as" | "nofile" | "stack" | "cpu") {
            r.pick(&["8388608", "unlimited", "-1", "infinity", "x", "4194304x"])
        } else {
            r.pick(&values)
        };
        let kind = if r.one_in(15) {
            r.pick(&["SOFT", "both", "--"])
        } else {
            r.pick(&["soft", "hard", "-"])
        };
        let blank = r.pick(&[" ", "\t", "   ", " \t"]);
        let end = r.pick(&["\n", "\n", "\n", " \n", " # comment\n", "\t\n"]);
        format!(
            "{}{blank}{kind}{blank}{item}{blank}{value}{end}",
            r.pick(&domains)
        )
    };
    let _ = std::fs::remove_dir_all(format!("{settings}/limits.d"));
    let files = [
        format!("{settings}/limits.conf"),
        "/etc/other.limits".into(),
        format!("{settings}/limits.d/1.conf"),
        format!("{settings}/limits.d/0.conf"),
        format!("{settings}/limits.d/x"),
    ];
    for f in files {
        let _ = std::fs::remove_file(&f);
        if !r.one_in(5) {
            write(&f, &some(r, 5, line));
        }
    }
    let _ = std::fs::remove_dir_all("/run/systemd/sessions/s");
    for i in 0..6 {
        let f = format!("/run/systemd/sessions/{i}");
        let _ = std::fs::remove_file(&f);
        if r.one_in(2) {
            let class = r.pick(&["user", "user", "user-early", "manager", "greeter", ""]);
            let user = r.pick(&["user", "root", "a", "a", "nobody"]);
            write(&f, &format!("USER={user}\nCLASS={class}\n"));
        }
    }
}

fn skeleton(r: &mut Random, vendor: &str) {
    for root in [
        "/etc/skel".to_owned(),
        format!("{vendor}/skel"),
        "/etc/other.skel".into(),
    ] {
        let _ = std::fs::remove_dir_all(&root);
        if r.one_in(5) {
            continue;
        }
        std::fs::create_dir_all(&root).unwrap();
        for name in [
            ".profile",
            "script",
            "dir/a",
            "dir/b",
            "dir/deep/c",
            "other/x",
        ] {
            if r.one_in(2) {
                let f = format!("{root}/{name}");
                write(&f, &format!("from {f}\n"));
                let mode = [0o644, 0o755, 0o600, 0o4711][r.below(4)];
                std::fs::set_permissions(&f, std::fs::Permissions::from_mode(mode)).unwrap();
            }
        }
        for (name, to) in [("link", "script"), ("dir/up", "../nothing")] {
            if r.one_in(3) {
                let _ = std::os::unix::fs::symlink(to, format!("{root}/{name}"));
            }
        }
    }
}

/// The arguments of a module, or things like them.
fn arguments(r: &mut Random, module: &str) -> String {
    let known: &[&str] = match module {
        "env" => &[
            "debug",
            "conffile=/etc/other.conf",
            "envfile=/etc/other.env",
            "conffile=",
            "envfile=",
            "envfile=/etc/none",
            "conffile=/etc/none",
            "readenv=0",
            "readenv=1",
            "readenv=x",
            "user_readenv=1",
            "user_envfile=env",
            "user_envfile=",
            "user_readenv=0",
        ],
        "limits" => &[
            "debug",
            "debug",
            "conf=/etc/other.limits",
            "conf=/etc/none",
            "set_all",
            "utmp_early",
            "noaudit",
        ],
        "umask" => &[
            "debug",
            "umask=027",
            "UMASK=0007",
            "umask=x",
            "usergroups",
            "NoUserGroups",
            "silent",
            "umask=",
        ],
        "mkhomedir" => &[
            "debug",
            "silent",
            "umask=077",
            "umask=0027",
            "umask=x",
            "skel=/etc/other.skel",
            "skel=/etc/none",
            "skel=",
        ],
        "nologin" => &[
            "successok",
            "file=/etc/other.nologin",
            "file=/etc",
            "file=/etc/none",
        ],
        "unix" => &[
            "debug",
            "audit",
            "nullok",
            "quiet",
            "no_pass_expiry",
            "broken_shadow",
            "likeauth",
            "try_first_pass",
            "remember=3",
            "rounds=x",
            "minlen=8",
            "sha512",
            "nullresetok",
        ],
        _ => &["x"],
    };
    some(r, 3, |r| {
        let a = if r.one_in(15) {
            r.pick(&["nothing", "debugx", "=", "file"])
        } else {
            r.pick(known)
        };
        format!(" {a}")
    })
}

#[test]
#[ignore = "needs $LIBPAM"]
fn same_modules_as_libpam() {
    if !in_namespace("tests::modules::same_modules_as_libpam") {
        return;
    }
    let (package, directories) = package_of_libpam();
    let log = mount_everything();
    let vendor = package.join("etc");
    for d in [
        &*vendor,
        Path::new("/home"),
        Path::new("/run/systemd/sessions"),
        Path::new("/run/wrappers"),
    ] {
        if d.exists() {
            mount(
                Some("tmpfs"),
                d,
                Some("tmpfs"),
                MsFlags::empty(),
                None::<&str>,
            )
            .unwrap();
        }
    }
    // Where nixpkgs has a program that is set-user-ID root. Here we are root.
    std::fs::create_dir_all("/run/wrappers/bin").unwrap();
    std::os::unix::fs::symlink(
        package.join("bin/unix_chkpwd"),
        "/run/wrappers/bin/unix_chkpwd",
    )
    .unwrap();
    std::fs::create_dir_all("/etc/pam.d").unwrap();
    std::fs::create_dir_all("/run/systemd/sessions").unwrap();
    let lib = Theirs::load();
    let settings = directories.settings.display().to_string();
    let directories = Directories {
        linked_in: true,
        ..directories
    };

    let n: u64 = std::env::var("N").map_or(10_000, |n| n.parse().unwrap());
    let seed: u64 = std::env::var("SEED").map_or(1, |n| n.parse().unwrap());
    let only = std::env::var("MODULE").ok();
    let mut count = std::collections::BTreeMap::<&str, [u64; 3]>::new();
    let mut different = 0;
    for i in seed..seed + n {
        let r = &mut Random(i.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
        let module = r.pick(&[
            "env",
            "limits",
            "limits",
            "umask",
            "mkhomedir",
            "nologin",
            "unix",
            "unix",
            "deny",
            "permit",
        ]);
        if only.as_deref().is_some_and(|o| o != module) {
            continue;
        }
        accounts(r);
        login_defs(r);
        environment(r, &settings);
        limits(r, &settings);
        skeleton(r, &vendor.display().to_string());
        for f in ["/etc/nologin", "/etc/other.nologin"] {
            let _ = std::fs::remove_file(f);
            if r.one_in(2) {
                write(f, r.pick(&["", "Closed.\n", "100%s\0x"]));
            }
        }
        let control = "[success=ok ignore=ignore default=bad]";
        let mut lines = String::new();
        for kind in ["auth", "account", "session"] {
            writeln!(
                lines,
                "{kind} {control} pam_{module}.so{}",
                arguments(r, module)
            )
            .unwrap();
        }
        write("/etc/pam.d/svc", &lines);
        write("/etc/pam.d/other", "session required pam_deny.so\n");

        let case = case_for_module(r, &USERS);
        let mut theirs = in_child(|| (theirs(&lib, &case, None).0, Vec::new()));
        theirs.1 = log.take();
        let ours = in_child(|| ours(&case, &directories));
        let c = count.entry(module).or_default();
        let good = theirs.0.lines().filter(|l| l.ends_with(": 0")).count();
        *c = [c[0] + 1, c[1] + good as u64, c[2] + theirs.1.len() as u64];
        if theirs != ours {
            different += 1;
            if different <= 3 {
                println!("SEED={i}: {module}\n{lines}{case:?}");
                for (t, o) in [
                    (theirs.0, ours.0),
                    (format!("{:#?}", theirs.1), format!("{:#?}", ours.1)),
                ] {
                    let none = std::iter::repeat("(nothing)");
                    let (t, o): (Vec<_>, Vec<_>) = (t.lines().collect(), o.lines().collect());
                    let lines = t.len().max(o.len());
                    let pairs = t
                        .into_iter()
                        .chain(none.clone())
                        .zip(o.into_iter().chain(none))
                        .take(lines);
                    if let Some((t, o)) = pairs.into_iter().find(|(t, o)| t != o) {
                        println!("  libpam {t}\n  ours   {o}");
                    }
                }
            }
        }
    }
    for (module, [runs, good, lines]) in &count {
        println!(
            "pam_{module}: {runs} configurations, {good} calls succeed, {lines} lines in the log"
        );
    }
    println!("{different} different");
    assert_eq!(different, 0);
}
