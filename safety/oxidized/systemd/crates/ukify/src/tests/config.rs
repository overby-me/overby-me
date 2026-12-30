use super::*;
use crate::options::Source;
use crate::tempfile::TempFile;

fn apply(ns: &mut Namespace, text: &str) -> Result {
    let file = TempFile::new("ukify-config", text.as_bytes())?;
    ns.apply_config_file(file.path())
}

fn text(s: &str) -> Option<Source> {
    Some(Source::Text(s.into()))
}

/// `test_apply_config()` of upstream, which looks at the settings before anything follows from them, too.
#[test]
fn upstream_vector() {
    let mut ns = Namespace::default();
    ns.initrd = Some(Vec::new());
    ns.positional = vec!["build".into()];
    apply(
        &mut ns,
        "
[UKI]
Linux = LINUX
Initrd = initrd1 initrd2
         initrd3
Cmdline = 1 2 3 4 5
          6 7 8
OSRelease = @some/path1
DeviceTree = some/path2
Splash = some/path3
Uname = 1.2.3
EFIArch=arm
Stub = some/path4
PCRBanks = sha512, sha1,
SigningEngine = engine1
SecureBootPrivateKey = some/path5
SecureBootCertificate = some/path6
SignKernel = no

[PCRSignature:NAME]
PCRPrivateKey = some/path7
PCRPublicKey = some/path8
Phases = enter-initrd, enter-initrd:leave-initrd:sysinit:ready:shutdown:final,
",
    )
    .unwrap();

    let check = |ns: &Namespace| {
        assert_eq!(ns.linux.as_deref(), Some(Path::new("LINUX")));
        assert_eq!(
            ns.initrd.as_deref(),
            Some(&["initrd1", "initrd2", "initrd3"].map(PathBuf::from)[..])
        );
        assert_eq!(ns.devicetree.as_deref(), Some(Path::new("some/path2")));
        assert_eq!(ns.splash.as_deref(), Some(Path::new("some/path3")));
        assert_eq!(ns.efi_arch.as_deref(), Some("arm".as_ref()));
        assert_eq!(ns.stub, Some(Source::Path("some/path4".into())));
        assert_eq!(
            ns.pcr_banks.as_deref(),
            Some(&["sha512".into(), "sha1".into()][..])
        );
        assert_eq!(ns.signing_engine.as_deref(), Some("engine1".as_ref()));
        assert_eq!(ns.sb_key, text("some/path5"));
        assert_eq!(ns.sign_kernel, Some(false));
        assert_eq!(ns.pcr_private_keys, Some(vec![Some("some/path7".into())]));
        assert_eq!(ns.pcr_public_keys, Some(vec![Some("some/path8".into())]));
        assert_eq!(
            ns.phase_path_groups,
            Some(vec![Some(vec![
                "enter-initrd".into(),
                "enter-initrd:leave-initrd:sysinit:ready:shutdown:final".into()
            ])])
        );
    };
    check(&ns);
    assert_eq!(ns.cmdline, text("1 2 3 4 5\n6 7 8"));
    assert_eq!(ns.os_release, text("@some/path1"));
    assert_eq!(ns.sb_cert, text("some/path6"));

    ns.finalize().unwrap();
    check(&ns);
    assert_eq!(ns.cmdline, text("1 2 3 4 5 6 7 8"));
    assert_eq!(ns.os_release, Some(Source::Path("some/path1".into())));
    assert_eq!(ns.sb_cert, Some(Source::Path("some/path6".into())));
}

/// The lists for signatures stay in step when a group does not have everything.
#[test]
fn groups() {
    let mut ns = Namespace::default();
    ns.pcr_private_keys = Some(vec![Some("0".into())]);
    apply(
        &mut ns,
        "
[PCRSignature:A]
PCRPrivateKey = a
[PCRSignature:B]
PCRPrivateKey = b
PolicyRef = b
",
    )
    .unwrap();
    assert_eq!(
        ns.pcr_private_keys,
        Some(vec![Some("0".into()), Some("a".into()), Some("b".into())])
    );
    assert_eq!(ns.policyrefs, Some(vec![None, None, Some("b".into())]));
}

#[test]
fn mistakes() {
    for (config, expected) in [
        ("x = y\n", "MissingSectionHeaderError"),
        (
            "[UKI]\nx\n= y\n",
            "[line  2]: 'x\\n'\n\t[line  3]: '= y\\n'",
        ),
        ("[PCRSignature:]\n", "cannot be empty"),
        ("[a:b:c]\n", "more than one \":\""),
        (
            "[UKI]\nSignKernel = perhaps",
            "Invalid boolean literal: 'perhaps'",
        ),
        (
            "[UKI]\nPCRBanks = a,,b",
            "Empty entry in PCR bank list 'a,,b'",
        ),
    ] {
        let e = apply(&mut Namespace::default(), config).unwrap_err();
        assert!(e.to_string().contains(expected), "{e}");
    }
}

#[test]
fn cmdline_of_the_plugin() {
    let sets = |config: &str| {
        let file = TempFile::new("ukify-config", config.as_bytes()).unwrap();
        sets_cmdline(Some(file.path()))
    };
    assert!(sets("[UKI]\nCmdline=\n"));
    assert!(sets("[DEFAULT]\nCmdline=x\n[UKI]\n"));
    assert!(!sets("[UKI]\n#Cmdline=x\nLinux=y"));
    assert!(!sets("not even a configuration file"));
}
