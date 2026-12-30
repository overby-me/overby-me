use super::*;

/// A root without children but one per key, all of which begin with another letter.
fn index(entries: &[(&str, &[(u32, &str)])]) -> Index {
    let mut data: Vec<u8> = [INDEX_MAGIC, INDEX_VERSION_MAJOR << 16, 0]
        .iter()
        .flat_map(|v| v.to_be_bytes())
        .collect();
    let mut offsets = std::collections::BTreeMap::new();
    for (key, values) in entries {
        offsets.insert(
            key.as_bytes()[0],
            data.len() as u32 | INDEX_NODE_PREFIX | INDEX_NODE_VALUES,
        );
        data.extend(key[1..].bytes().chain([0]));
        data.extend((values.len() as u32).to_be_bytes());
        for (priority, value) in *values {
            data.extend(priority.to_be_bytes());
            data.extend(value.bytes().chain([0]));
        }
    }
    let (first, last) = (
        *offsets.keys().next().unwrap(),
        *offsets.keys().last().unwrap(),
    );
    let root = data.len() as u32 | INDEX_NODE_CHILDS;
    data.extend([first, last]);
    data.extend((first..=last).flat_map(|c| offsets.get(&c).copied().unwrap_or(0).to_be_bytes()));
    data[8..12].copy_from_slice(&root.to_be_bytes());
    Index(Box::new(data))
}

fn context(config: &str) -> KmodCtx {
    let mut c = Config::default();
    c.parse_file(config);
    let ctx = KmodCtx::new("/lib/modules/0".into(), c);
    let indexes = [
        (
            MODULES_DEP,
            index(&[
                ("autofs4", &[(0, "kernel/fs/autofs/autofs4.ko.xz:")]),
                (
                    "vsock_loopback",
                    &[(
                        0,
                        "kernel/net/vsock_loopback.ko: kernel/net/vsock.ko kernel/lib/base.ko",
                    )],
                ),
                ("foo_bar", &[(0, "/extra/foo-bar.ko: kernel/lib/base.ko")]),
                ("base", &[(0, "kernel/lib/base.ko:")]),
            ]),
        ),
        (
            MODULES_ALIAS,
            index(&[
                ("pci:v0000[18]AF4*", &[(7, "virtio-pci"), (3, "other")]),
                ("*:cpu", &[(1, "all")]),
            ]),
        ),
        (
            MODULES_BUILTIN,
            index(&[("ipv6", &[(0, "kernel/net/ipv6/ipv6.ko")])]),
        ),
    ];
    for (name, index) in indexes {
        assert!(ctx.indexes[name].set(Some(index)).is_ok());
    }
    ctx
}

#[test]
fn names_and_aliases_are_looked_up() {
    let ctx = context("alias net-pf-* foo-bar\nalias net-pf-10 ipv6\nremove gone /bin/true");
    assert_eq!(ctx.lookup("autofs4").unwrap(), ["autofs4"]);
    assert_eq!(ctx.lookup("vsock-loopback").unwrap(), ["vsock_loopback"]);
    assert_eq!(ctx.lookup("net-pf-10").unwrap(), ["foo_bar", "ipv6"]);
    assert_eq!(
        ctx.lookup("pci:v00001AF4d1").unwrap(),
        ["other", "virtio_pci"]
    );
    assert_eq!(ctx.lookup("pci:v00002AF4d1").unwrap(), [""; 0]);
    assert_eq!(ctx.lookup("x86:cpu").unwrap(), ["all"]);
    assert_eq!(ctx.lookup("ipv6").unwrap(), ["ipv6"]);
    assert_eq!(ctx.lookup("gone").unwrap(), ["gone"]);
    assert_eq!(ctx.lookup("nonexistent").unwrap(), [""; 0]);
    assert_eq!(
        ctx.dep("foo_bar"),
        Some(("/extra/foo-bar.ko".into(), vec!["base".into()]))
    );
}

#[test]
fn dependencies_are_loaded_first() {
    let ctx = context("softdep vsock pre: autofs4 post: foo_bar");
    let mut list = Vec::new();
    ctx.get_probe_list("vsock_loopback", true, &mut HashSet::new(), &mut list);
    let list: Vec<_> = list.iter().map(|m| (m.name.as_str(), m.required)).collect();
    // There is no index entry for vsock, which would list base too.
    assert_eq!(
        list,
        [
            ("base", true),
            ("autofs4", false),
            ("vsock", true),
            ("base", false),
            ("foo_bar", false),
            ("vsock_loopback", true)
        ]
    );
}

#[test]
fn configuration_is_parsed() {
    let mut c = Config::default();
    c.parse_file(
        "# comment\noptions snd-hda a=1 \\\n  b=2\nblacklist  evil-one\ninstall x  /bin/false; true\nalias one\nunknown a b\n",
    );
    c.parse_kcmdline(
        "root=/dev/sda1 modprobe.blacklist=a,b-c snd-hda.c=3 quiet snd.d=\"1 2\" \"snd.e=1 2\"\n",
    );
    let pair = |a: &str, b: &str| (a.to_owned(), b.to_owned());
    assert_eq!(
        c.options,
        [
            pair("snd_hda", "a=1   b=2"),
            pair("snd_hda", "c=3"),
            pair("snd", "d=\"1 2\""),
            pair("snd", "e=\"1 2\"")
        ]
    );
    assert_eq!(c.install, [pair("x", "/bin/false; true")]);
    assert_eq!(
        c.blacklist,
        ["evil_one", "a", "b-c"].map(str::to_owned).into()
    );
    assert!(c.aliases.is_empty());
}

/// The files of the running kernel, if there are any.
#[test]
fn files_of_depmod_are_understood() {
    let Ok(ctx) = module_setup_context() else {
        return;
    };
    let Some(index) = ctx.index(MODULES_DEP) else {
        return;
    };
    let text = std::fs::read_to_string(format!("{}/modules.dep", ctx.dirname)).unwrap();
    for line in text.lines() {
        let path = line.split(':').next().unwrap();
        let name = modname_normalize(path.rsplit('/').next().unwrap());
        assert_eq!(index.search(&name), Some(line.trim_end()));
    }
}
