//! `testsuite/` of kmod, as far as it is about what we have of libkmod. Its programs replace functions of the C library to get into the
//! root directories next to them. Ours read the same directories and compare with the same `correct.txt`. The names are kmod's.

use super::*;
use std::path::PathBuf;

/// How many `DEFINE_TEST` make up the testsuite of kmod 31. What the others want is in docs/TEST-OVERRIDES.md.
const ALL: usize = 93;

struct Root(PathBuf);

impl Root {
    fn new(name: &str) -> Self {
        let testsuite = std::env::var_os("KMOD_TESTSUITE").expect("$KMOD_TESTSUITE");
        let root = PathBuf::from(testsuite).join("rootfs-pristine").join(name);
        assert!(root.is_dir(), "{root:?}");
        Self(root)
    }

    fn read(&self, file: &str) -> String {
        std::fs::read_to_string(self.0.join(file)).unwrap()
    }

    fn context(&self, release: &str) -> KmodCtx {
        let root = self.0.to_str().unwrap();
        let dirname = format!("{root}/lib/modules/{release}");
        let config = Config::read(root, &dirname).unwrap();
        KmodCtx::new(dirname, config)
    }

    /// `modprobe --show-depends`
    fn show_depends(&self, module: &str) -> String {
        let ctx = self.context("4.4.4");
        let mut text = String::new();
        for name in ctx.lookup(module).unwrap() {
            let mut list = Vec::new();
            ctx.get_probe_list(&name, true, &mut HashSet::new(), &mut list);
            for m in list {
                if let Some((path, _)) = ctx.dep(&m.name) {
                    let path = path.strip_prefix(self.0.to_str().unwrap()).unwrap_or(&path);
                    text += &format!("insmod {path} {}", ctx.get_options(&m.name));
                    // There is a space behind each of them.
                    text += if text.ends_with(' ') { "\n" } else { " \n" };
                }
            }
        }
        text
    }

    /// The options in `modprobe -c`, which has a list of the indexes after them.
    fn options(&self) -> String {
        let config = Config::read(self.0.to_str().unwrap(), "/nowhere").unwrap();
        let options = config.options.iter();
        let options: String = options
            .map(|(module, option)| format!("options {module} {option}\n"))
            .collect();
        options + "\n# End of configuration files. Dumping indexes now:\n\n"
    }
}

fn blacklist_1() {
    let ctx = Root::new("test-blacklist").context("0");
    let names = ["pcspkr", "pcspkr2", "floppy", "ext4"];
    let left: Vec<_> = names
        .into_iter()
        .filter(|n| !ctx.config.blacklist.contains(*n))
        .collect();
    assert_eq!(left, ["pcspkr2", "ext4"]);
}

fn test_dependencies() {
    let ctx = Root::new("test-dependencies").context("4.0.20-kmod");
    let (_, mut deps) = ctx.dep(&alias_normalize("mod-foo").unwrap()).unwrap();
    deps.sort();
    assert_eq!(deps, ["mod_foo_a", "mod_foo_b", "mod_foo_c"]);
}

fn test_load_resources() {
    for (root, builtin_alias) in [
        ("test-init-load-resources", false),
        ("test-init-load-resources-empty-builtin-aliases-bin", true),
    ] {
        let ctx = Root::new(root).context("5.6.0");
        ctx.load_resources();
        for name in INDEXES {
            let there = ctx.indexes[name].get().is_some_and(Option::is_some);
            assert_eq!(there, builtin_alias || name != MODULES_BUILTIN_ALIAS);
        }
        assert!(ctx.lookup("nonexistent").unwrap().is_empty());
    }
}

fn test_initstate_from_lookup() {
    let ctx = Root::new("test-initstate").context("4.4.4");
    let found = ctx.lookup("fake-builtin").unwrap();
    assert_eq!(found, ["fake_builtin"]);
    assert_eq!(ctx.get_initstate(&found[0]), Ok(InitState::Builtin));
}

fn test_initstate_from_name() {
    let ctx = Root::new("test-initstate").context("4.4.4");
    let name = modname_normalize("fake-builtin");
    assert_eq!(ctx.get_initstate(&name), Ok(InitState::Builtin));
}

fn modprobe_show_depends() {
    let root = Root::new("test-modprobe/show-depends");
    assert_eq!(root.show_depends("mod-loop-a"), root.read("correct.txt"));
    let correct = root.read("correct-mod-simple.txt");
    assert_eq!(root.show_depends("mod-simple"), correct);
}

fn modprobe_show_alias_to_none() {
    let root = Root::new("test-modprobe/alias-to-none");
    assert_eq!(root.show_depends("mod-simple"), root.read("correct.txt"));
}

fn modprobe_builtin() {
    let root = Root::new("test-modprobe/builtin");
    assert_eq!(
        module_load_and_warn(&root.context("4.4.4"), "unix", true),
        Ok(())
    );
}

fn modprobe_builtin_lookup_only() {
    let root = Root::new("test-modprobe/builtin");
    let found = root.context("4.4.4").lookup("unix").unwrap();
    assert_eq!(found.join("\n") + "\n", root.read("correct.txt"));
}

fn modprobe_softdep_loop() {
    let root = Root::new("test-modprobe/softdep-loop");
    let text = root.show_depends("mod-loop-b");
    // Like libkmod it tries the first one again, which is there then.
    let mut paths: Vec<_> = text.lines().collect();
    paths.dedup();
    let expected =
        ["mod-loop-b", "mod-loop-a"].map(|m| format!("insmod /lib/modules/4.4.4/kernel/{m}.ko "));
    assert_eq!(paths, expected);
}

fn modprobe_param_kcmdline_show_deps() {
    let root = Root::new("test-modprobe/module-param-kcmdline");
    assert_eq!(root.show_depends("mod-simple"), root.read("correct.txt"));
}

fn modprobe_param_kcmdline_2_to_8() {
    for i in 2..=8 {
        let root = Root::new(&format!("test-modprobe/module-param-kcmdline{i}"));
        assert_eq!(root.options(), root.read("correct.txt"), "{i}");
    }
}

fn modprobe_external() {
    let root = Root::new("test-modprobe/external");
    let expected = "insmod /lib/modules/external/mod-simple.ko \n";
    assert_eq!(root.show_depends("mod-simple"), expected);
}

fn from_name() {
    let names = [
        "ext4",
        "balbalbalbbalbalbalbalbalbalbal",
        "snd-hda-intel",
        "snd-timer",
        "iTCO_wdt",
    ];
    let text: String = names
        .into_iter()
        .map(|n| format!("modname: {}\n", modname_normalize(n)))
        .collect();
    let correct = Root::new("test-new-module/from_name").read("correct.txt");
    assert_eq!(text, correct.trim_end_matches('\n').to_owned() + "\n");
}

fn from_alias() {
    let root = Root::new("test-new-module/from_alias");
    let found = root.context("0").lookup("ext4.*").unwrap();
    assert_eq!(found, ["ext4"]);
    assert_eq!(root.read("correct.txt").trim_end(), "modname: ext4");
}

fn alias_1() {
    let text: String = [
        "test1234",
        "test[abcfoobar]2211",
        "bar[aaa][bbbb]sss",
        "kmod[p.b]lib",
        "[az]1234[AZ]",
    ]
    .into_iter()
    .map(|input| {
        let output = alias_normalize(input).unwrap();
        let len = output.len();
        format!("input   {input}\nreturn  0\nlen     {len}\noutput  {output}\n\n")
    })
    .collect();
    assert_eq!(text, Root::new("test-util").read("alias-correct.txt"));
}

fn test_freadline_wrapped() {
    let root = Root::new("test-util");
    let correct = root.read("freadline_wrapped-correct.txt");
    // After each line there is the number of those that it was made from.
    let expected: Vec<_> = correct.lines().step_by(2).collect();
    let lines = wrapped_lines(&root.read("freadline_wrapped-input.txt"));
    assert_eq!(lines, expected);
}

fn test_underscores() {
    for (input, output) in [
        ("aa-bb-cc_", "aa_bb_cc_"),
        ("-aa-bb-cc-", "_aa_bb_cc_"),
        ("-aa[-bb-]cc-", "_aa[-bb-]cc_"),
        ("-aa-[bb]-cc-", "_aa_[bb]_cc_"),
        ("-aa-[b-b]-cc-", "_aa_[b-b]_cc_"),
        ("-aa-b[-]b-cc", "_aa_b[-]b_cc"),
    ] {
        assert_eq!(alias_normalize(input).as_deref(), Some(output));
    }
}

#[test]
#[ignore = "needs $KMOD_TESTSUITE"]
fn testsuite_of_kmod() {
    let tests: [(fn(), usize); 17] = [
        (blacklist_1, 1),
        (test_dependencies, 1),
        (test_load_resources, 2),
        (test_initstate_from_lookup, 1),
        (test_initstate_from_name, 1),
        (modprobe_show_depends, 2),
        (modprobe_show_alias_to_none, 1),
        (modprobe_builtin, 1),
        (modprobe_builtin_lookup_only, 1),
        (modprobe_softdep_loop, 1),
        (modprobe_param_kcmdline_show_deps, 1),
        (modprobe_param_kcmdline_2_to_8, 7),
        (modprobe_external, 1),
        (from_name, 1),
        (from_alias, 1),
        (alias_1, 1),
        (test_freadline_wrapped, 1),
    ];
    let mut n = 1;
    test_underscores();
    for (test, cases) in tests {
        test();
        n += cases;
    }
    println!("{n} of the {ALL} tests of kmod apply and pass");
    assert_eq!(n, 26);
}
