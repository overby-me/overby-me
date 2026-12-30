//! The plugins of kernel-install, compared with upstream's scripts: the same output and status, and the same files.
//!
//! `KERNEL_INSTALL_PLUGINS_REFERENCE=.../lib/kernel/install.d cargo test -p kernel-install --test plugins -- --ignored --nocapture`, with a shell,
//! coreutils and grep in `$PATH`. `$KERNEL_INSTALL_TEST` is upstream's `test-kernel-install.sh`, which wants ukify and its plugin next to our
//! kernel-install. `$N` is the number of cases, `$SEED` decides which ones. 50-depmod.install is only compared if
//! /lib/modules can be written to, which should be that of a sandbox.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::{MetadataExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// xorshift64*
struct Random(u64);

impl Random {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        ((self.0.wrapping_mul(0x2545_f491_4f6c_dd1d) >> 33) % n as u64) as usize
    }

    fn chance(&mut self, percent: usize) -> bool {
        self.below(100) < percent
    }

    fn pick<'a, T: ?Sized>(&mut self, from: &[&'a T]) -> &'a T {
        from[self.below(from.len())]
    }
}

struct Plugin {
    name: &'static str,
    ours: &'static str,
}

const LOADERENTRY: Plugin = Plugin {
    name: "90-loaderentry.install",
    ours: env!("CARGO_BIN_EXE_kernel-install-90-loaderentry"),
};
const UKI_COPY: Plugin = Plugin {
    name: "90-uki-copy.install",
    ours: env!("CARGO_BIN_EXE_kernel-install-90-uki-copy"),
};
const DEPMOD: Plugin = Plugin {
    name: "50-depmod.install",
    ours: env!("CARGO_BIN_EXE_kernel-install-50-depmod"),
};

/// One call. `@` in arguments and variables stands for the directory.
#[derive(Debug, Default)]
struct Call {
    args: Vec<String>,
    env: Vec<(&'static str, String)>,
}

/// A file with contents, or a directory
type Files = Vec<(String, Option<String>)>;

const TOKENS: [&str; 3] = ["the-token", "3e0484f3634a418b8e6a39e8828b03e3", "a b"];
const MACHINE_ID: &str = "3e0484f3634a418b8e6a39e8828b03e3";
const VERSIONS: [&str; 3] = ["1.1.1", "2.0-rc1", "3.4.5-foo+bar"];

fn files(r: &mut Random) -> Files {
    let mut files = vec![
        ("src/linux".into(), Some("kernel".into())),
        ("src/image.efi".into(), Some("an image".into())),
        ("src/a initrd".into(), Some("initrd".into())),
        ("src/dir/initrd".into(), Some("another".into())),
        ("staging".into(), None),
    ];
    let mut add = |chance: usize, r: &mut Random, name: &str, contents: &[&str]| {
        if r.chance(chance) {
            files.push((name.into(), Some(r.pick(contents).into())));
        }
    };
    let options = [
        "opt1\n# commented line\nopt2\n",
        "\n  \n\topt1   opt2 # x\n #y\n",
        "root=/dev/sda1 systemd.machine_id=1234",
        "",
        "# nothing\n",
        "a\\b \"c d\" $e\n",
    ];
    add(70, r, "conf/cmdline", &options);
    let trees = [
        "subdir/whatever.dtb\n",
        "whatever.dtb",
        "  x.dtb \t\n",
        "",
        "\n",
        "missing.dtb",
    ];
    let n = if r.chance(85) { 3 } else { trees.len() };
    add(40, r, "conf/devicetree", &trees[..n]);
    add(90, r, "conf/subdir/whatever.dtb", &["DTB"]);
    add(90, r, "conf/whatever.dtb", &["dtb"]);
    add(90, r, "conf/x.dtb", &["dtb x"]);
    let tries = ["56\n", "3", " 7 \n", "007\n9", "", "x", "-1", "3 4"];
    let n = if r.chance(85) { 4 } else { tries.len() };
    add(35, r, "conf/tries", &tries[..n]);
    for name in [
        "microcode",
        "microcode.img",
        "initrd",
        "initrd-2",
        "initrd.d/x",
        "other",
    ] {
        add(
            if name.contains('/') { 3 } else { 25 },
            r,
            &format!("staging/{name}"),
            &["staged"],
        );
    }
    add(40, r, "staging/uki.efi", &["staged image"]);
    for name in ["one.addon.efi", "two.addon.efi", ".hidden", "dir/x"] {
        add(
            30,
            r,
            &format!("staging/uki.efi.extra.d/{name}"),
            &["addon"],
        );
        add(
            30,
            r,
            &format!("src/image.efi.extra.d/{name}"),
            &["other addon"],
        );
    }
    // What was there before
    for version in VERSIONS {
        for token in TOKENS {
            for (suffix, contents) in [("", "old"), ("+3", "old, 3"), ("+3-1", "old, 3-1")] {
                add(
                    15,
                    r,
                    &format!("boot/loader/entries/{token}-{version}{suffix}.conf"),
                    &[contents],
                );
                add(
                    15,
                    r,
                    &format!("boot/EFI/Linux/{token}-{version}{suffix}.efi"),
                    &[contents],
                );
            }
            add(
                15,
                r,
                &format!("boot/EFI/Linux/{token}-{version}.efi.extra.d/a/b"),
                &["old addon"],
            );
            add(
                10,
                r,
                &format!("boot/{token}/{version}/initrd"),
                &["old initrd"],
            );
        }
        add(
            10,
            r,
            &format!("boot/initramfs-{version}.img"),
            &["old initrd"],
        );
    }
    files
}

fn call(r: &mut Random) -> Call {
    let version = r.pick(&VERSIONS);
    let token = if r.chance(95) {
        r.pick(&TOKENS[..2])
    } else {
        TOKENS[2]
    };
    let verb = r.pick(&["add", "add", "add", "add", "remove", "remove"]);
    let verb = if r.chance(97) { verb } else { "inspect" };
    let mut args = vec![
        verb.to_owned(),
        version.into(),
        format!("@/boot/{token}/{version}"),
    ];
    if r.chance(97) {
        args.push(
            r.pick(&["@/src/linux", "@/src/image.efi", "@/src/image.efi"])
                .into(),
        );
        for _ in 0..r.below(3) {
            let n = if r.chance(90) { 2 } else { 4 };
            args.push(
                r.pick(
                    &[
                        "@/src/a initrd",
                        "@/src/dir/initrd",
                        "@/src/missing",
                        "@/src/dir",
                    ][..n],
                )
                .into(),
            );
        }
    } else {
        args.truncate(r.below(5));
    }

    let mut env = Vec::new();
    let mut set = |r: &mut Random, chance: usize, name, values: &[&str]| {
        if r.chance(chance) {
            env.push((name, r.pick(values).to_owned()));
        }
    };
    set(
        r,
        98,
        "KERNEL_INSTALL_LAYOUT",
        &["bls", "bls", "uki", "uki", "other"],
    );
    set(r, 97, "KERNEL_INSTALL_VERBOSE", &["0", "1", "1"]);
    set(r, 98, "KERNEL_INSTALL_MACHINE_ID", &[MACHINE_ID]);
    set(r, 98, "KERNEL_INSTALL_ENTRY_TOKEN", &[token]);
    // Without it 90-uki-copy.install would write to the root directory.
    set(
        r,
        100,
        "KERNEL_INSTALL_BOOT_ROOT",
        &["@/boot", "@/boot", "@/boot", "@/missing"],
    );
    set(r, 60, "BOOT_MNT", &["@/boot", "@/boot", "/", "@", "@/bo"]);
    set(r, 85, "KERNEL_INSTALL_CONF_ROOT", &["@/conf"]);
    set(r, 97, "KERNEL_INSTALL_STAGING_AREA", &["@/staging"]);
    set(r, 30, "KERNEL_INSTALL_BOOT_ENTRY_TYPE", &["type1", "type2"]);
    set(r, 20, "KERNEL_INSTALL_ENTRY_NAME", &["custom name", "x+y"]);
    Call { args, env }
}

#[derive(Debug, PartialEq, Eq)]
struct Outcome {
    status: Vec<Option<i32>>,
    stdout: String,
    stderr: String,
    files: BTreeMap<String, String>,
}

fn collect(dir: &Path, prefix: &str, files: &mut BTreeMap<String, String>) {
    for entry in fs::read_dir(dir).unwrap().flatten() {
        let name = format!("{prefix}{}", entry.file_name().to_string_lossy());
        let meta = entry.metadata().unwrap();
        let data = if meta.is_dir() {
            collect(&entry.path(), &format!("{name}/"), files);
            String::new()
        } else {
            String::from_utf8_lossy(&fs::read(entry.path()).unwrap()).into_owned()
        };
        files.insert(name, format!("{:o} {data}", meta.mode()));
    }
}

/// The shell names the line of the script, and has more to say if a variable is no number.
fn normalize(text: &str, dir: &str, program: &str) -> String {
    let text = text.replace(dir, "@").replace(program, "PLUGIN");
    let mut out = String::new();
    for line in text.lines() {
        if line.contains("integer expected") {
            continue;
        }
        let mut parts = line.splitn(3, ": ");
        let (first, second, rest) = (parts.next(), parts.next(), parts.next());
        match (first, second, rest) {
            (Some("PLUGIN"), Some(n), Some(rest)) if n.starts_with("line ") => {
                out += &format!("PLUGIN: {rest}\n");
            }
            _ => out += &format!("{line}\n"),
        }
    }
    out
}

fn run(program: &[OsString], calls: &[Call], files: &Files, dir: &Path) -> Outcome {
    let _ = fs::remove_dir_all(dir);
    fs::create_dir_all(dir.join("boot")).unwrap();
    for (name, contents) in files {
        let path = dir.join(name);
        if let Some(contents) = contents {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, contents).unwrap();
        } else {
            fs::create_dir_all(path).unwrap();
        }
    }
    let at = dir.display().to_string();
    let name = program.last().unwrap().to_string_lossy().into_owned();
    let mut outcome = Outcome {
        status: Vec::new(),
        stdout: String::new(),
        stderr: String::new(),
        files: BTreeMap::new(),
    };
    for call in calls {
        // kernel-install makes the directory of the entry for this layout.
        let is = |name: &str, value: &str| call.env.iter().any(|(n, v)| *n == name && v == value);
        if is("KERNEL_INSTALL_LAYOUT", "bls")
            && let [verb, version, entry, ..] = &call.args[..]
            && verb == "add"
            && version != "2.0-rc1"
        {
            fs::create_dir_all(entry.replace('@', &at)).unwrap();
        }
        let output = Command::new(&program[0])
            .args(&program[1..])
            .args(call.args.iter().map(|a| a.replace('@', &at)))
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap())
            .env("LC_COLLATE", "C.UTF-8")
            .envs(call.env.iter().map(|(n, v)| (n, v.replace('@', &at))))
            .stdin(Stdio::null())
            .output()
            .unwrap();
        outcome.status.push(output.status.code());
        outcome.stdout += &normalize(&String::from_utf8_lossy(&output.stdout), &at, &name);
        outcome.stderr += &normalize(&String::from_utf8_lossy(&output.stderr), &at, &name);
    }
    collect(dir, "", &mut outcome.files);
    for data in outcome.files.values_mut() {
        *data = data.replace(&at, "@").replace(&name, "PLUGIN");
    }
    outcome
}

fn number(name: &str, default: usize) -> usize {
    let value = std::env::var(name).ok();
    value.and_then(|v| v.parse().ok()).unwrap_or(default)
}

fn show(a: &Outcome, b: &Outcome) -> String {
    let mut out = String::new();
    if (&a.status, &a.stdout, &a.stderr) != (&b.status, &b.stdout, &b.stderr) {
        out += &format!(
            "script: {:?}\n{}{}ours: {:?}\n{}{}",
            a.status, a.stdout, a.stderr, b.status, b.stdout, b.stderr
        );
    }
    for name in a.files.keys().chain(b.files.keys()) {
        let (x, y) = (a.files.get(name), b.files.get(name));
        if x != y {
            out += &format!("{name}:\n  script: {x:?}\n  ours:   {y:?}\n");
        }
    }
    out
}

fn compare(plugin: &Plugin, dir: &Path) {
    let reference = std::env::var("KERNEL_INSTALL_PLUGINS_REFERENCE").unwrap();
    // The names are the same, since they show in the entries. Neither is the interpreter where the scripts say.
    let ours = dir.join("ours").join(plugin.name);
    fs::create_dir_all(ours.parent().unwrap()).unwrap();
    let _ = fs::remove_file(&ours);
    symlink(plugin.ours, &ours).unwrap();
    let script = [
        OsString::from("sh"),
        format!("{reference}/{}", plugin.name).into(),
    ];
    let (n, seed) = (number("N", 500), number("SEED", 1) as u64);
    let (mut good, mut different) = (0, 0);
    for i in 0..n {
        let mut r = Random((seed << 32 | i as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
        let files = files(&mut r);
        let calls: Vec<Call> = (0..1 + r.below(3)).map(|_| call(&mut r)).collect();
        // One after the other in the same place, since the path of the partition matters.
        let a = run(&script, &calls, &files, &dir.join("work"));
        let b = run(&[ours.clone().into()], &calls, &files, &dir.join("work"));
        good += usize::from(a.status.iter().all(|s| *s == Some(0)));
        if a != b {
            different += 1;
            if different <= number("SHOW", 5) {
                println!("{} {i}: {calls:#?}\n{}", plugin.name, show(&a, &b));
            }
        }
    }
    println!(
        "{}: {n} cases, {good} succeed with upstream's script, {different} differ",
        plugin.name
    );
    assert_eq!(different, 0);
    assert!(good * 3 > n, "hardly any case works");
}

fn directory(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("kernel-install-{}-{name}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
#[ignore = "needs $KERNEL_INSTALL_PLUGINS_REFERENCE"]
fn loaderentry() {
    let dir = directory("loaderentry");
    compare(&LOADERENTRY, &dir);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
#[ignore = "needs $KERNEL_INSTALL_PLUGINS_REFERENCE"]
fn uki_copy() {
    let dir = directory("uki-copy");
    compare(&UKI_COPY, &dir);
    fs::remove_dir_all(dir).unwrap();
}

/// Upstream's script takes the entries of 1.1.10 along with those of 1.1.1.
#[test]
fn similar_versions() {
    let dir = directory("similar");
    let names = [
        "t-1.1.1.conf",
        "t-1.1.1+3-1.conf",
        "t-1.1.10.conf",
        "t-1.1.10+3.conf",
        "t-1.1.1-x.conf",
    ];
    let files: Files = names
        .iter()
        .map(|n| (format!("boot/loader/entries/{n}"), Some("x".into())))
        .collect();
    let call = Call {
        args: ["remove", "1.1.1", "@/boot/t/1.1.1"]
            .map(Into::into)
            .to_vec(),
        env: vec![
            ("KERNEL_INSTALL_LAYOUT", "bls".into()),
            ("KERNEL_INSTALL_MACHINE_ID", MACHINE_ID.into()),
            ("KERNEL_INSTALL_ENTRY_TOKEN", "t".into()),
            ("KERNEL_INSTALL_BOOT_ROOT", "@/boot".into()),
        ],
    };
    let outcome = run(
        &[LOADERENTRY.ours.into()],
        &[call],
        &files,
        &dir.join("work"),
    );
    let left: Vec<_> = outcome
        .files
        .keys()
        .filter_map(|f| f.strip_prefix("boot/loader/entries/"))
        .collect();
    assert_eq!(outcome.status, [Some(0)]);
    assert_eq!(left, ["t-1.1.1-x.conf", "t-1.1.10+3.conf", "t-1.1.10.conf"]);
    fs::remove_dir_all(dir).unwrap();
}

/// With depmod, or a program that says how it was called
#[test]
#[ignore = "needs $KERNEL_INSTALL_PLUGINS_REFERENCE"]
fn depmod() {
    let modules = Path::new("/lib/modules");
    if fs::write(modules.join("test"), "").is_err() {
        println!("/lib/modules cannot be written to, skipping");
        return;
    }
    fs::remove_file(modules.join("test")).unwrap();
    let reference = std::env::var("KERNEL_INSTALL_PLUGINS_REFERENCE").unwrap();
    let script = [
        OsString::from("sh"),
        format!("{reference}/{}", DEPMOD.name).into(),
    ];
    let root = modules.join("1.1.1");
    let mut count = 0;
    for verb in ["add", "remove", "inspect", ""] {
        for verbose in ["0", "1", ""] {
            for kernel in [true, false] {
                for entry_type in ["", "type1"] {
                    let outcomes = [&script[..], &[DEPMOD.ours.into()]].map(|program| {
                        let _ = fs::remove_dir_all(&root);
                        fs::create_dir_all(if kernel {
                            root.join("kernel")
                        } else {
                            root.clone()
                        })
                        .unwrap();
                        for name in [
                            "modules.dep",
                            "modules.alias.bin",
                            "modules.order",
                            "modules.builtin",
                        ] {
                            fs::write(root.join(name), "").unwrap();
                        }
                        let output = Command::new(&program[0])
                            .args(&program[1..])
                            .args([verb, "1.1.1"])
                            .env("KERNEL_INSTALL_VERBOSE", verbose)
                            .env("KERNEL_INSTALL_BOOT_ENTRY_TYPE", entry_type)
                            .stdin(Stdio::null())
                            .output()
                            .unwrap();
                        let mut files = BTreeMap::new();
                        collect(&root, "", &mut files);
                        let name = program.last().unwrap().to_string_lossy();
                        let text = |s: &[u8]| {
                            normalize(&String::from_utf8_lossy(s), "/lib/modules", &name)
                        };
                        Outcome {
                            status: vec![output.status.code()],
                            stdout: text(&output.stdout),
                            stderr: text(&output.stderr),
                            files,
                        }
                    });
                    assert_eq!(
                        outcomes[0], outcomes[1],
                        "{verb} {verbose} {kernel} {entry_type}"
                    );
                    count += 1;
                }
            }
        }
    }
    fs::remove_dir_all(&root).unwrap();
    println!("{}: {count} cases are the same", DEPMOD.name);
}

/// `test-kernel-install.sh` with our programs, unchanged. It has a second script look into the plugin 60-ukify.install, which is about
/// functions in Python: crates/ukify has a unit test for these cases.
#[test]
#[ignore = "needs $KERNEL_INSTALL_TEST"]
fn upstream() {
    let script = std::env::var("KERNEL_INSTALL_TEST").unwrap();
    let dir = directory("upstream");
    let programs = Path::new(env!("CARGO_BIN_EXE_kernel-install"))
        .parent()
        .unwrap();
    let plugin = |name: &str, program: &Path| {
        let link = dir.join(name);
        symlink(program, &link).unwrap();
        link
    };
    let ukify = programs.join("ukify");
    let ukify_install = programs.join("kernel-install-60-ukify");
    assert!(
        ukify.is_file() && ukify_install.is_file(),
        "build ukify first"
    );
    let output = Command::new("bash")
        .arg(script)
        .arg(env!("CARGO_BIN_EXE_kernel-install"))
        .arg(plugin(LOADERENTRY.name, Path::new(LOADERENTRY.ours)))
        .arg(plugin(UKI_COPY.name, Path::new(UKI_COPY.ours)))
        .arg(ukify)
        .arg(plugin("60-ukify.install", &ukify_install))
        .arg("true")
        .arg("/usr/lib/systemd/boot/efi/linuxx64.efi.stub")
        .env("SYSTEMD_DEFAULT_LOCALE", "C.UTF-8")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    let last: Vec<_> = stderr.lines().rev().take(20).collect();
    assert!(output.status.success(), "{last:#?}");
    // It ends with this.
    assert!(
        stderr.contains("+ test -f") && stderr.contains("uki-boot/EFI/Linux/the-token-2.0.0+3.efi")
    );
    fs::remove_dir_all(dir).unwrap();
}
