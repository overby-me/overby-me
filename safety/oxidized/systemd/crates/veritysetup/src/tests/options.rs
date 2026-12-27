use super::*;

fn parse(options: &str) -> Result<Args> {
    let mut args = Args::default();
    parse_options(&mut args, options).map(|()| args)
}

#[test]
fn ignored() {
    for s in [
        "",
        ",",
        "noauto,_netdev,,nofail",
        "foo,foo=bar",
        "tpm2-measure-nvpcr=a/b",
    ] {
        assert_eq!(parse(s), Ok(Args::default()), "{s}");
    }
}

#[test]
fn values() {
    let args = parse(
        "ignore-corruption,superblock=no,format=0,data-block-size=1K,hash-block-size=512,data-blocks=7,hash-offset=1M,salt=0aff,uuid=0d318174-56b0-4d6e-a324-ac1e7e7d235d,hash=sha512,fec-device=LABEL=x,fec-offset=512,fec-roots=24,root-hash-signature=base64:AAEC",
    )
    .unwrap();
    assert_eq!(
        args,
        Args {
            hash: Some("sha512".into()),
            superblock: false,
            format: 0,
            data_block_size: 1024,
            hash_block_size: 512,
            data_blocks: 7,
            hash_offset: 1024 * 1024,
            salt: Some(vec![0x0a, 0xff]),
            salt_size: 2,
            uuid: Some("0d318174-56b0-4d6e-a324-ac1e7e7d235d".into()),
            activate_flags: CRYPT_ACTIVATE_READONLY | CRYPT_ACTIVATE_IGNORE_CORRUPTION,
            fec_what: Some("/dev/disk/by-label/x".into()),
            fec_offset: 512,
            fec_roots: 24,
            root_hash_signature: RootHashSignature::This(vec![0, 1, 2]),
        }
    );
    let salt = |s| {
        let args = parse(s).unwrap();
        (args.salt, args.salt_size)
    };
    assert_eq!(salt("salt=ff,salt=-"), (None, 0));
    assert_eq!(salt("salt=-,salt="), (None, 32));
    // The signature used to be an argument.
    for s in ["auto", "root-hash-signature=auto"] {
        let args = parse(s).unwrap();
        assert_eq!(args.root_hash_signature, RootHashSignature::Auto, "{s}");
    }
}

#[test]
fn refused() {
    for s in [
        "superblock=x",
        "format=2",
        "data-block-size=256",
        "data-block-size=1536",
        "hash-block-size=1M",
        "data-blocks=x",
        "hash-offset=513",
        "salt=x",
        "uuid=x",
        "fec-device=x",
        "fec-device=/a/../b",
        "fec-roots=1",
        "fec-roots=25",
        "root-hash-signature=foo",
        "base64:!",
    ] {
        assert!(parse(s).is_err(), "{s}");
    }
}
