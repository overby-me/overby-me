use super::*;

fn parse(options: &str) -> Result<Args> {
    let mut args = Args::default();
    parse_crypt_config(&mut args, options).map(|()| args)
}

/// These options change nothing.
#[track_caller]
fn ignored(options: &str) {
    assert_eq!(parse(options), Ok(Args::default()), "{options}");
}

#[test]
fn options_for_others_and_nonsense_are_ignored() {
    for s in [
        "noauto,nofail,_netdev,keyfile-timeout=5s,x-initrd.attach",
        "check=foo,loud",
        "size=257",
        "size=x",
        "sector-size=0",
        "sector-size=513",
        "sector-size=8192",
        "tries=x",
        "keyfile-erase=x",
        "password-echo=x",
        "password-cache=x",
        "tpm2-measure-pcr=24",
        "tpm2-measure-keyslot-nvpcr=a/b",
        "tpm2-measure-bank=sha256",
        "headless=x",
        "readonly=1",
        "cipher",
    ] {
        ignored(s);
    }
}

#[test]
fn volume_types() {
    let volume_type = |s| parse(s).unwrap().volume_type;
    for (s, t) in [
        ("luks", VolumeType::AnyLuks),
        ("key-slot=1", VolumeType::AnyLuks),
        ("header=/foo", VolumeType::AnyLuks),
        ("bitlk,header=/foo", VolumeType::AnyLuks),
        ("tcrypt,header=/foo", VolumeType::Tcrypt),
        ("tcrypt-keyfile=/foo", VolumeType::Tcrypt),
        ("veracrypt", VolumeType::Tcrypt),
        ("bitlk", VolumeType::Bitlk),
        ("swap", VolumeType::Plain),
        ("tmp=xfs", VolumeType::Plain),
        ("luks,plain", VolumeType::Plain),
    ] {
        assert_eq!(volume_type(s), Some(t), "{s}");
    }
    assert_eq!(volume_type("discard"), None);
}

#[test]
fn values() {
    let args = parse(
        "cipher=aes-xts-plain64,size=512,sector-size=4096,key-slot=8,keyfile-size=16,keyfile-offset=32,keyfile-erase,tries=0,timeout=0,offset=1,skip=2,token-timeout=5s",
    )
    .unwrap();
    assert_eq!(args.cipher.as_deref(), Some("aes-xts-plain64"));
    assert_eq!(
        (args.key_size, args.sector_size, args.key_slot),
        (64, 4096, 8)
    );
    assert_eq!((args.keyfile_size, args.keyfile_offset), (16, 32));
    assert!(args.keyfile_erase);
    assert_eq!((args.tries, args.timeout), (0, USEC_INFINITY));
    assert_eq!((args.offset, args.skip), (1, 2));
    assert_eq!(args.token_timeout_usec, 5 * USEC_PER_SEC);
    // A comma can be escaped.
    assert_eq!(parse("hash=a\\,b").unwrap().hash.as_deref(), Some("a,b"));
}

#[test]
fn refused() {
    for s in [
        "header=foo",
        "header=/foo,header=/bar",
        "offset=x",
        "skip=-1",
        "pkcs11-uri=foo",
        "pkcs11-uri=auto,password-cache=yes",
        "pkcs11-uri=auto,password-cache=read-only",
        "fido2-cid=!",
        "tpm2-pcrs=99",
        "tpm2-signature=foo",
        "tpm2-pcrlock=foo",
        "link-volume-key=foo",
        "link-volume-key=foo::%user",
    ] {
        assert!(parse(s).is_err(), "{s}");
    }
}

#[test]
fn passwords() {
    type A = AskPasswordFlags;
    let flags = |s| parse(s).unwrap().ask_password_flags;
    let cache = A::ACCEPT_CACHED | A::PUSH_CACHE;
    assert_eq!(flags(""), cache);
    assert_eq!(flags("password-cache=no"), A::empty());
    assert_eq!(flags("password-cache=read-only"), A::ACCEPT_CACHED);
    assert_eq!(flags("password-echo=yes"), cache | A::ECHO);
    assert_eq!(flags("password-echo=no"), cache | A::SILENT);
    assert_eq!(flags("password-echo=no,password-echo=masked"), cache);
    assert_eq!(flags("headless"), cache | A::HEADLESS);
    assert_eq!(flags("headless,headless=0"), cache);
    // A PIN that is wrong counts.
    assert_eq!(flags("pkcs11-uri=auto"), A::empty());
}

#[test]
fn tokens() {
    type F = Fido2EnrollFlags;
    let args = parse("fido2-cid=AAEC,fido2-pin=1,fido2-uv=0").unwrap();
    assert_eq!(args.fido2_cid, Some(vec![0, 1, 2]));
    assert_eq!(args.fido2_device, TokenChoice::Auto);
    assert_eq!(args.fido2_manual_flags, F::PIN | F::UP_IF_NEEDED);
    let args = parse("fido2-device=/dev/hidraw1,fido2-cid=auto").unwrap();
    assert_eq!(args.fido2_cid, None);
    assert_eq!(args.fido2_device.as_deref(), Some("/dev/hidraw1"));

    let args = parse("tpm2-device=/dev/tpmrm0,tpm2-device=auto,tpm2-pcrs=7+11,tpm2-pin=1").unwrap();
    assert_eq!(args.tpm2_device, TokenChoice::Auto);
    assert_eq!(args.tpm2_pcr_mask, Some(1 << 7 | 1 << 11));
    assert!(args.tpm2_pin);

    let measure = |s| {
        let args = parse(s).unwrap();
        (args.tpm2_measure_pcr, args.tpm2_measure_keyslot_nvpcr)
    };
    assert_eq!(measure("tpm2-measure-pcr=yes").0, Some(15));
    assert_eq!(measure("tpm2-measure-pcr=1").0, Some(1));
    assert_eq!(measure("tpm2-measure-pcr=yes,tpm2-measure-pcr=no").0, None);
    assert_eq!(
        measure("tpm2-measure-keyslot-nvpcr=yes").1.as_deref(),
        Some("cryptsetup")
    );
    assert_eq!(
        measure("tpm2-measure-keyslot-nvpcr=foo").1.as_deref(),
        Some("foo")
    );
    assert_eq!(
        measure("tpm2-measure-keyslot-nvpcr=foo,tpm2-measure-keyslot-nvpcr=").1,
        None
    );
}

#[test]
fn link_volume_key() {
    let link = |s| {
        let args = parse(&format!("link-volume-key={s}")).unwrap();
        [
            args.link_keyring,
            args.link_key_type,
            args.link_key_description,
        ]
    };
    let some = |s: &str| Some(s.to_owned());
    assert_eq!(link("@u::foo"), [some("@u"), None, some("foo")]);
    assert_eq!(
        link("bar::%logon:foo:x"),
        [some("%:bar"), some("logon"), some("foo:x")]
    );
}
