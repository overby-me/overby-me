use super::*;

#[test]
fn coredump_filter_to_from_string() {
    for (i, f) in CoredumpFilter::ALL.iter().enumerate() {
        let n = f.to_string();
        assert_eq!(CoredumpFilter::from_string(&n), Some(*f));
        assert_eq!(coredump_filter_mask_from_string(&n), Ok(1 << i));
    }
}

#[test]
fn coredump_filter_mask() {
    let mask = coredump_filter_mask_from_string;
    let bit = |f: CoredumpFilter| 1u64 << f as u32;

    assert_eq!(mask("default"), Ok(COREDUMP_FILTER_MASK_DEFAULT));
    assert_eq!(mask("all"), Ok(COREDUMP_FILTER_MASK_ALL));
    assert_eq!(
        mask("  default\tdefault\tdefault  "),
        Ok(COREDUMP_FILTER_MASK_DEFAULT)
    );
    assert!(mask("defaulta").is_err());
    assert!(mask("default defaulta default").is_err());
    assert!(mask("default default defaulta").is_err());
    assert_eq!(
        mask("private-anonymous default"),
        Ok(COREDUMP_FILTER_MASK_DEFAULT)
    );
    assert_eq!(
        mask("shared-file-backed shared-dax"),
        Ok(bit(CoredumpFilter::SharedFileBacked) | bit(CoredumpFilter::SharedDax))
    );
    assert_eq!(
        mask("private-file-backed private-dax 0xF"),
        Ok(bit(CoredumpFilter::PrivateFileBacked) | bit(CoredumpFilter::PrivateDax) | 0xF)
    );
    assert_eq!(mask("11"), Ok(0x11));
    assert_eq!(mask("0x1101"), Ok(0x1101));
    assert_eq!(mask("0"), Ok(0));
    assert_eq!(mask("all"), Ok(COREDUMP_FILTER_MASK_ALL));
}

const SUDO_AMD64: &str = "210000000000000000f01b57ff7f00003300000000000000300e0000000000001000000000000000fffbebbf000000000600\
     000000000000001000000000000011000000000000006400000000000000030000000000000040e05926ac55000004000000\
     00000000380000000000000005000000000000000d00000000000000070000000000000000602cb0407f0000080000000000\
     000000000000000000000900000000000000907c5a26ac5500000b00000000000000e8030000000000000c00000000000000\
     00000000000000000d00000000000000e8030000000000000e00000000000000e80300000000000017000000000000000100\
     0000000000001900000000000000a9161b57ff7f00001a0000000000000002000000000000001f00000000000000ea2f1b57\
     ff7f00000f00000000000000b9161b57ff7f000000000000000000000000000000000000";
const SLEEP32_I686: &str = "200000005055eef7210000000050eef733000000300e000010000000fffbebbf060000000010000011000000640000000300\
     0000348004080400000020000000050000000c000000070000000070eef7080000000000000009000000609004080b000000\
     e80300000c000000e80300000d000000e80300000e0000000a0000001700000001000000190000009b25ffff1a0000000200\
     00001f000000ee3fffff0f000000ab25ffff000000000000000000000000000000000000000000000000";

#[test]
fn auxv_has_credentials() {
    let parse = |class, hex: &str| {
        let mut a = Auxv::default();
        parse_auxv(
            crate::log::LOG_ERR,
            class,
            &crate::hexdecoct::unhexmem(hex).unwrap(),
            &mut a,
        )
        .map(|()| a)
    };
    let expect = |at_secure, uid, euid, gid, egid| Auxv {
        at_secure: Some(at_secure),
        uid: Some(uid),
        euid: Some(euid),
        gid: Some(gid),
        egid: Some(egid),
    };

    assert_eq!(
        parse(ELFCLASS64, SUDO_AMD64),
        Ok(expect(true, 1000, 0, 1000, 1000))
    );
    assert_eq!(
        parse(ELFCLASS32, SLEEP32_I686),
        Ok(expect(true, 1000, 1000, 1000, 10))
    );
    assert_eq!(parse(ELFCLASS64, &SUDO_AMD64[..32]), Err(Errno::ENODATA));
    assert_eq!(parse(ELFCLASS64, &SUDO_AMD64[..34]), Err(Errno::EIO));
    assert_eq!(parse(0, SUDO_AMD64), Err(Errno::EPROTONOSUPPORT));
}
