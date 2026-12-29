//! `src/test/test-crypto-util.c`. The module that has this as its tests is one of the two ways to do cryptography.

use sd_basic::Errno;
use sd_basic::hexdecoct::hexmem;
use sd_basic::log::LOG_DEBUG;
use sd_basic::sha256::sha256_direct;

use super::*;
use crate::crypto_util::library::tests::{self as library, hex, rsa_pkey_new};
use crate::crypto_util::{
    Argon2IdParameters, CertificateSource, EVP_PKEY_EC, EVP_PKEY_RSA, NID_SECP384R1, NID_SECP521R1,
    NID_X9_62_PRIME256V1, parse_openssl_certificate_source_argument,
};

/// The library makes keys and signatures for the other way too, and takes its results.
fn available() -> bool {
    library::available()
}

fn verify(pkey: &Pkey, sig: &[u8], msg: &[u8]) -> bool {
    library::verify(&openssl_pubkey_to_pem(pkey).unwrap(), sig, msg)
}

fn rsa_oaep_decrypt(
    pkey: &Pkey,
    digest_alg: &str,
    label: Option<&[u8]>,
    data: &[u8],
) -> Option<Vec<u8>> {
    library::rsa_oaep_decrypt(&pkey.to_pem().unwrap(), digest_alg, label, data)
}

#[test]
fn digest_in_pieces() {
    if !available() {
        return;
    }
    let mut d = DigestContext::new("SHA256").unwrap();
    d.update(b"some ").unwrap();
    d.update(b"").unwrap();
    d.update(b"data").unwrap();
    assert_eq!(d.finish(), openssl_digest("SHA256", b"some data"));
    assert_eq!(DigestContext::new("waldo").err(), Some(Errno::EOPNOTSUPP));
}

#[test]
fn openssl_pkey_from_pem() {
    if !available() {
        return;
    }
    let key_ecc = hex(
        "2d2d2d2d2d424547494e205055424c4943204b45592d2d2d2d2d0a4d466b77457759484b6f5a497a6a3043415159494b6f5a497a6a30444151634451674145726a6e4575424c73496c3972687068777976584e50686a346a426e500a44586e794a304b395579724e6764365335413532542b6f5376746b436a365a726c34685847337741515558706f426c532b7448717452714c35513d3d0a2d2d2d2d2d454e44205055424c4943204b45592d2d2d2d2d0a",
    );
    let pkey_ecc = openssl_pubkey_from_pem(&key_ecc).unwrap();
    assert_eq!(pkey_ecc.base_id(), EVP_PKEY_EC);
    let expected_x = hex("ae39c4b812ec225f6b869870caf5cd3e18f88c19cf0d79f22742bd532acd81de");
    let expected_y = hex("92e40e764fea12bed9028fa66b9788571b7c004145e9a01952fad1eab51a8be5");
    assert_eq!(
        ecc_pkey_to_curve_x_y(&pkey_ecc),
        Ok((NID_X9_62_PRIME256V1, expected_x, expected_y))
    );
    assert_eq!(
        openssl_pubkey_to_pem(&pkey_ecc).unwrap().as_bytes(),
        key_ecc
    );

    let key_rsa = hex(
        "2d2d2d2d2d424547494e205055424c4943204b45592d2d2d2d2d0a4d494942496a414e42676b71686b6947397730424151454641414f43415138414d49494243674b4341514541795639434950652f505852337a436f63787045300a6a575262546c3568585844436b472f584b79374b6d2f4439584942334b734f5a31436a5937375571372f674359363170697838697552756a73413464503165380a593445336c68556d374a332b6473766b626f4b64553243626d52494c2f6675627771694c4d587a41673342575278747234547545443533527a373634554650640a307a70304b68775231496230444c67772f344e67566f314146763378784b4d6478774d45683567676b73733038326332706c354a504e32587677426f744e6b4d0a5471526c745a4a35355244436170696e7153334577376675646c4e735851357746766c7432377a7637344b585165616d704c59433037584f6761304c676c536b0a79754774586b6a50542f735542544a705374615769674d5a6f714b7479563463515a58436b4a52684459614c47587673504233687a766d5671636e6b47654e540a65774944415141420a2d2d2d2d2d454e44205055424c4943204b45592d2d2d2d2d0a",
    );
    let pkey_rsa = openssl_pubkey_from_pem(&key_rsa).unwrap();
    assert_eq!(pkey_rsa.base_id(), EVP_PKEY_RSA);
    let expected_n = hex(
        "c95f4220f7bf3d7477cc2a1cc691348d645b4e5e615d70c2906fd72b2eca9bf0fd5c80772ac399d428d8efb52aeff80263ad698b1f22b91ba3b00e1d3f57bc638137961526ec9dfe76cbe46e829d53609b99120bfdfb9bc2a88b317cc0837056471b6be13b840f9dd1cfbeb85053ddd33a742a1c11d486f40cb830ff8360568d4016fdf1c4a31dc7030487982092cb34f36736a65e493cdd97bf0068b4d90c4ea465b59279e510c26a98a7a92dc4c3b7ee76536c5d0e7016f96ddbbcefef829741e6a6a4b602d3b5ce81ad0b8254a4cae1ad5e48cf4ffb140532694ad6968a0319a2a2adc95e1c4195c29094610d868b197bec3c1de1cef995a9c9e419e3537b",
    );
    let expected_e = hex("010001");
    assert_eq!(rsa_pkey_to_n_e(&pkey_rsa), Ok((expected_n, expected_e)));
}

#[test]
fn rsa_pkey_n_e() {
    if !available() {
        return;
    }
    let n = hex(
        "e3975a2124a7c9fe57752d106314ff62f6da731632eac221f1c0255bdcf2a34eeb21e3ab89ba8759ddad3b68be99463c7f03f3d004028a35e6f7c6596aeab2558d490f1e1c38aed2ff796bda8d6d55704eefb6ac55842dd6e606bb707f66acc02f0db2aed0dabab885bd0c850f1bdc8ac4b6bc1f74858db8ca2ab57a3d4217c091e9cd78727a2e36b8126ea629e81fecc69b0bea601000a6c0b749c5be16f53f4fa9f208a581d804234eb6526ba3fee9822d58d1ab9cac2761d7f630eb7ad6054dff0856d41aea219e1adfd87256aa1532202a070f4b1044e718d1f38bbc5a4b1fcb024f04afaafda5edeacfdf0d0bdf35c359acd059e3edb5024e588458f9b5",
    );
    let e = 0x10001_u32.to_be_bytes();
    let pkey = rsa_pkey_from_n_e(&n, &e).unwrap();
    let sig = hex(
        "14b53e0c6ad99a350c3d7811e8160f4ae03ad159815bb91bddb9735b833588df2eac221fbd3fc4ece0dd63bfaeddfdaf4ae67021e759f3638bc194836413414f54e8c4d01c9c37fa4488ea2ef772276b8a33822a53c97b1c35acfb4bc621cfb8fad88f0cf7d5491f05236886afbf9ed47f9469536482f50f74a20defa59d99676bed62a17b5eb98641df5a2f8080fa4b24f2749cc152fa65ba34c14022fcb27f1b36f52021950d7b9b6c3042c50b84cfb7d55a5f9235bfd58e1bf1f604eb93416c5fb5fd90cb68f1270dfa9daf67f52c604f62c2f2beee5e7e672b0e6e9833dd43dba99b77668540c850c9a81a5ea7aaf6297383e6135bd64572362333121fc7",
    );
    assert!(verify(&pkey, &sig, b"this is a secret"));
    assert!(!verify(&pkey, &hex("1234"), b"this is a secret"));
    assert_eq!(rsa_pkey_to_n_e(&pkey), Ok((n, vec![1, 0, 1])));
}

#[test]
fn ecc_pkey_curve_x_y() {
    if !available() {
        return;
    }
    let x = hex("2830d2c8f65d3efbef12303b968b91692f8bd04045dcb8a9656374e4ae61d818");
    let y = hex("8a80750f76729defdcc2a4bc1a91c22e60109dd6e1ffde634a650a20bab172e9");
    let pkey = ecc_pkey_from_curve_x_y(NID_X9_62_PRIME256V1, &x, &y).unwrap();
    let sig = hex(
        "3045022100f6ca10f7ed57a020679899b26dd5ac5a1079265885e2a6477f527b6a3f02b5ca02207b550eb3e7b69360aff977f7f6afac99c3f28266b6c5338ce373f6b59263000a",
    );
    assert!(verify(&pkey, &sig, b"this is a secret"));
    assert!(!verify(&pkey, &hex("1234"), b"this is a secret"));
    assert_eq!(
        ecc_pkey_to_curve_x_y(&pkey),
        Ok((NID_X9_62_PRIME256V1, x, y))
    );
}

/// The highest byte of x is zero.
#[test]
fn ecc_pkey_curve_x_y_leading_zero() {
    if !available() {
        return;
    }
    let key = hex(
        "2d2d2d2d2d424547494e205055424c4943204b45592d2d2d2d2d0a4d485977454159484b6f5a497a6a3043415159464b34454541434944596741454147625a626d4a32534231424a4879633178674f7a4a646e67586767566254700a5a76515070516b54564779387362777677734872635a4871307a5a76782f316c4336787a5a64615648433147303835786c636c4a7770435a57685571576866730a2f6a70337a436d6e446a49754a79505735435148494930652b575a47706263490a2d2d2d2d2d454e44205055424c4943204b45592d2d2d2d2d0a",
    );
    let pkey = openssl_pubkey_from_pem(&key).unwrap();
    let expected_x = hex(
        "0066d96e6276481d41247c9cd7180ecc976781782055b4e966f40fa50913546cbcb1bc2fc2c1eb7191ead3366fc7fd65",
    );
    let expected_y = hex(
        "0bac7365d6951c2d46d3ce7195c949c290995a152a5a17ecfe3a77cc29a70e322e2723d6e42407208d1ef96646a5b708",
    );
    assert_eq!(
        ecc_pkey_to_curve_x_y(&pkey),
        Ok((NID_SECP384R1, expected_x, expected_y))
    );
}

/// The field is not a whole number of bytes wide, and x fits into one byte less.
#[test]
fn ecc_pkey_curve_x_y_p521() {
    if !available() {
        return;
    }
    let key = hex(
        "2d2d2d2d2d424547494e205055424c4943204b45592d2d2d2d2d0a4d4947624d42414742797147534d343941674547425375424241416a41344747414151416f527a475046566f7935437a474b6c385359757848345764365375470a4c66674135624d2b527258474c31794273584b443434366f4c30767530664e71717a6e667a456d3959395447634a394c385771784a3774325665514255466e460a6b6a2f49324137637a4843625a6b6b795753796656706e39666b70414542473166354c53464d7244667965664953324573353035334a366441434462796458550a435958353948514f4c443044794f3851734d6f3d0a2d2d2d2d2d454e44205055424c4943204b45592d2d2d2d2d0a",
    );
    let pkey = openssl_pubkey_from_pem(&key).unwrap();
    let expected_x = hex(
        "00a11cc63c5568cb90b318a97c498bb11f859de92b862df800e5b33e46b5c62f5c81b17283e38ea82f4beed1f36aab39dfcc49bd63d4c6709f4bf16ab127bb7655e4",
    );
    let expected_y = hex(
        "015059c5923fc8d80edccc709b664932592c9f5699fd7e4a401011b57f92d214cac37f279f212d84b39d39dc9e9d0020dbc9d5d40985f9f4740e2c3d03c8ef10b0ca",
    );
    assert_eq!(
        ecc_pkey_to_curve_x_y(&pkey),
        Ok((NID_SECP521R1, expected_x, expected_y))
    );
}

#[test]
fn invalid() {
    if !available() {
        return;
    }
    let key = hex("2d2d2d2d2d424547494e205055424c4943204b45592d2d2d2d2d0a4d466b7b");
    assert_eq!(openssl_pubkey_from_pem(&key).err(), Some(Errno::EOPNOTSUPP));
}

#[test]
fn digest_size_test() {
    if !available() {
        return;
    }
    for (alg, size) in [
        ("sha1", 20),
        ("sha-1", 20),
        ("sha224", 28),
        ("sha256", 32),
        ("sha384", 48),
        ("sha512", 64),
        ("sha-224", 28),
        ("sha2-224", 28),
        ("sha-256", 32),
        ("sha2-256", 32),
        ("sha-384", 48),
        ("sha2-384", 48),
        ("sha-512", 64),
        ("sha2-512", 64),
        ("sha3-224", 28),
        ("sha3-256", 32),
        ("sha3-384", 48),
        ("sha3-512", 64),
        ("sm3", 32),
        ("md5", 16),
    ] {
        assert_eq!(openssl_digest_size(alg), Ok(size), "{alg}");
        assert_eq!(
            openssl_digest_size(&alg.to_ascii_uppercase()),
            Ok(size),
            "{alg}"
        );
    }
    assert_eq!(openssl_digest_size("invalid.alg"), Err(Errno::EOPNOTSUPP));
}

#[test]
fn digest_many() {
    if !available() {
        return;
    }
    let digest = |alg: &str, expect: &str, data: &[&[u8]]| {
        assert_eq!(openssl_digest_many(alg, data), Ok(hex(expect)));
    };
    let test: &[u8] = b"test";

    // Empty digests
    digest("SHA1", "da39a3ee5e6b4b0d3255bfef95601890afd80709", &[]);
    digest(
        "SHA256",
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
        &[],
    );
    digest(
        "SHA384",
        "38b060a751ac96384cd9327eb1b1e36a21fdb71114be07434c0cc7bf63f6e1da274edebfe76f65fbd51ad2f14898b95b",
        &[],
    );
    digest(
        "SHA512",
        "cf83e1357eefb8bdf1542850d66d8007d620e4050b5715dc83f4a921d36ce9ce47d0d13c5d85f2b0ff8318d2877eec2f63b931bd47417a81a538327af927da3e",
        &[],
    );

    digest("SHA1", "a94a8fe5ccb19ba61c4c0873d391e987982fbbd3", &[test]);
    digest(
        "SHA256",
        "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08",
        &[test],
    );
    digest(
        "SHA384",
        "768412320f7b0aa5812fce428dc4706b3cae50e02a64caa16a782249bfe8efc4b7ef1ccb126255d196047dfedf17a0a9",
        &[test],
    );
    digest(
        "SHA512",
        "ee26b0dd4af7e749aa1a8ee3c10ae9923f618980772e473f8819a5d4940e0db27ac185f8a0e1d5f84f88bc887fd67b143732c304cc5fa9ad8e6f57f50028a8ff",
        &[test],
    );

    let h1 = hex(
        "e9ff2b6dfbc03b8dd0471a0f23840334e3ef51c64a325945524563c0375284a092751eca8d084fae22f74a104559a0ee8339d1845538481e674e6d31d4f63089",
    );
    let h2 = hex(
        "5b6e809933a1b8d5a4a6bb62e20b36ae82d9408141e7479d0aa067273bd2d04007fb1977bad549d54330a49ed98f82b495ba",
    );
    let h3 = hex("d2aeef94d7ba2a");
    let h4 = hex(
        "1557db45ded3e38c79b5bb25c83ade42fa7d13047ef1b9a0b21a3c2ab2d4eee5c75e2927ce643163addbda65331035850a436c0acffc723f419e1d1cbf04c9064e6d850580c0732a12600f9feb",
    );

    let i1 = &h1[..];
    let i2 = &h2[..];
    let i3 = &h3[..];
    let i4 = &h4[..];

    digest(
        "SHA1",
        "8e7c659a6331508b06adf98b430759dafb92fc43",
        &[i1, i2, i3, i4],
    );
    digest(
        "SHA256",
        "4d6be38798786a5500651c1a02d96aa010e9d7b2bece1695294cd396d456cde8",
        &[i1, i2, i3, i4],
    );
    digest(
        "SHA384",
        "82e6ec14f8d90f1ae1fd4fb7f415ea6fdb674515b13092e3e548a8d37a8faed30cda8ea613ec2a015a51bc578dacc995",
        &[i1, i2, i3, i4],
    );
    digest(
        "SHA512",
        "21fe5beb15927257a9143ff59010e51d4c65c7c5237b0cd9a8db3c3fabe429be3a0759f9ace3cdd70f6ea543f998bec9bc3308833d70aa1bd380364de872a62c",
        &[i1, i2, i3, i4],
    );

    digest(
        "SHA256",
        "0e0ed67d6717dc08dd6f472f6c35107a92b8c2695dcba344b884436f97a9eb4d",
        &[i1, i1, i1, i4],
    );

    digest(
        "SHA256",
        "8fe8b8d1899c44bfb82e1edc4ff92642db5b2cb25c4210ea06c3846c757525a8",
        &[i1, i1, i1, i4, i4, i4, i4, i3, i3, i2],
    );
}

#[test]
fn hmac_many() {
    if !available() {
        return;
    }
    let hmac = |alg: &str, key: &str, expect: &str, data: &[&[u8]]| {
        let (key, expect) = (hex(key), hex(expect));
        if data.len() < 2 {
            let data = data.first().copied().unwrap_or_default();
            assert_eq!(openssl_hmac(alg, &key, data).unwrap()[..], expect);
        }
        assert_eq!(openssl_hmac_many(alg, &key, data).unwrap()[..], expect);
    };
    let key1 = "760eb6845073862c1914c6d188bf8214"; // pragma: allowlist secret
    let key2 = "0628d1a5f83fce99779e12e2336d87046d42d74b755f00d9f72350668860fd00"; // pragma: allowlist secret
    let key3 = "b61158912b76348c54f104629924be4178b8a9c9459c3a6e9daa1885445a61fccc1aa0f749c31f3ade4e227f64dd0e86a94b25c2e181f044af22d0a8c07074c3";
    let test: &[u8] = b"test";

    // Empty digests
    hmac(
        "SHA1",
        key1,
        "EB9725FC9A99A652C3171E0863984AC42461F88B",
        &[],
    );
    hmac(
        "SHA256",
        key1,
        "82A15D4DD5F583CF8F06D3E447DF0FDFF95A24E29229934B48BD0A5B4E0ADC85",
        &[],
    );
    hmac(
        "SHA384",
        key1,
        "C60F15C4E18736750D91095ADA148C4179825A487CCA3AE047A2FB94F85A5587AB6AF57678AA79715FEF848129C108C3",
        &[],
    );
    hmac(
        "SHA512",
        key1,
        "2B10DC9BFC0349400F8965482EA149C1C51C865BB7B16097623F41C14CF6C8A678724BFAE0CE842EED899C12CC17B5D8C4287F72BE788532FE7CF0BE2EBCD447",
        &[],
    );

    hmac(
        "SHA1",
        key2,
        "F9AA74F129681E91807EB264EA6E1B5C5F9B4CFD",
        &[],
    );
    hmac(
        "SHA256",
        key2,
        "B4ADEBF8B3044A5B0668B742C0A49B61D8380F89938C84794C92567F5A33CC7D",
        &[],
    );
    hmac(
        "SHA384",
        key2,
        "E5EACAB7A13CF5BE60FA228D771E183CD6E57536BB9EAFC34A6BB52B1B1324BD6FB8A1713F91EC040790AE97F5672D53",
        &[],
    );
    hmac(
        "SHA512",
        key2,
        "75A597D83A6270FC3204DE741E76DEFCF42D3E1812C71E41EEA8C0F23C07315822E83BE8B54705CB00FEF4CE1BAF80E3975414925C83BF3719CEBC27DD133F7D",
        &[],
    );

    hmac(
        "SHA1",
        key3,
        "4B8EACB3C3935ACC8C58995C89F16020FC993569",
        &[],
    );
    hmac(
        "SHA256",
        key3,
        "520E8C0323A1994D58EF5456611BCB6CD701399B24F8FBA0B5A3CD3186780E8E",
        &[],
    );
    hmac(
        "SHA384",
        key3,
        "52ADAF691EFDC377B7349EAA45EE1BFAFA27CAC1FFE08B942C80426D1CA9F3464E3A71D611DA0B415435E82D6EE9F34A",
        &[],
    );
    hmac(
        "SHA512",
        key3,
        "22D8C17BAF591E07CD2BD58A1B3D76D5904EC45C9099F0171A243F07611E25208A395833BC3F9BBD425636FD8D574BE1A1A367DCB6C40AD3C06E2B57E8FD2729",
        &[],
    );

    // test message
    hmac(
        "SHA1",
        key2,
        "DEE6313BE6391523D0B2B326890F13A65F3965B2",
        &[test],
    );
    hmac(
        "SHA256",
        key2,
        "496FF3E9DA52B2B490CD5EAE23457F8A33E61AB7B42F6E6374B7629CFBE1FCED",
        &[test],
    );
    hmac(
        "SHA384",
        key2,
        "F5223F750D671453CA6159C1354242DB13E0189CB79AC73E4964F623181B00C811A596F7CE3408DDE06B96C6D792F41E",
        &[test],
    );
    hmac(
        "SHA512",
        key2,
        "8755A8B0D85D89AFFE7A15702BBA0F835CDE454334EC952ED777A30035D6BD9407EA5DF8DCB89814C1DF7EE215022EA68D9D2BC4E4B299CD6F55CD60C269A706",
        &[test],
    );

    let h1 = hex(
        "e9ff2b6dfbc03b8dd0471a0f23840334e3ef51c64a325945524563c0375284a092751eca8d084fae22f74a104559a0ee8339d1845538481e674e6d31d4f63089",
    );
    let h2 = hex(
        "5b6e809933a1b8d5a4a6bb62e20b36ae82d9408141e7479d0aa067273bd2d04007fb1977bad549d54330a49ed98f82b495ba",
    );
    let h3 = hex("d2aeef94d7ba2a");
    let h4 = hex(
        "1557db45ded3e38c79b5bb25c83ade42fa7d13047ef1b9a0b21a3c2ab2d4eee5c75e2927ce643163addbda65331035850a436c0acffc723f419e1d1cbf04c9064e6d850580c0732a12600f9feb",
    );

    let i1 = &h1[..];
    let i2 = &h2[..];
    let i3 = &h3[..];
    let i4 = &h4[..];

    hmac(
        "SHA1",
        key2,
        "28C041532012BFF1B7C87B2A15A8C43EB8037D27",
        &[i1, i2, i3, i4],
    );
    hmac(
        "SHA256",
        key2,
        "F8A1FBDEE3CD383EA2B4940A3C8E72F443DB5B247016C9F84E2D2FEF3C5A0A23",
        &[i1, i2, i3, i4],
    );
    hmac(
        "SHA384",
        key2,
        "4D2AB0516F1F5C73BD0761407E0AF42361C1CAE761685FC65D1199598315EE3DCA4DB88E4D96FB06C2DA215A33FA9CE9",
        &[i1, i2, i3, i4],
    );
    hmac(
        "SHA512",
        key2,
        "E9BF8FC6FDE75FD5E4EF2DF399EE675C57B60C59A7B331F30535FDE68D8072185552E9A8BFA2008C52437F1BCC1472D16FBCF2A77C37339752938E42D2642150",
        &[i1, i2, i3, i4],
    );

    hmac(
        "SHA256",
        key3,
        "94D4E4B55368A533F6A7FDCC3B93E1F283BB1CA387BB5D14FAFF44A009EDF040",
        &[i1, i1, i1, i4],
    );

    hmac(
        "SHA256",
        key3,
        "5BE1F4D9C2AFAA2BB3F58FCE967BC7D3084BB8F512659875BDA634991145B0F0",
        &[i1, i1, i1, i4, i4, i4, i4, i3, i3, i2],
    );
}

#[test]
fn kdf_hkdf_derive_test() {
    if !available() {
        return;
    }
    let check = |digest: &str, key: &str, salt: &str, info: &str, expected: &str| {
        let (key, salt, info, expected) = (hex(key), hex(salt), hex(info), hex(expected));
        let derived = kdf_hkdf_derive(digest, &key, &salt, &info, expected.len());
        assert_eq!(derived.unwrap()[..], expected);
    };
    // RFC 5869, Appendix A.1
    check(
        "SHA256",
        "0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b",
        "000102030405060708090a0b0c",
        "f0f1f2f3f4f5f6f7f8f9",
        "3cb25f25faacd57a90434f64d0362f2a2d2d0a90cf1a5a4c5db02d56ecc4c5bf34007208d5b887185865",
    );

    // How the kernel derives the identifier of an fscrypt v2 master key: no salt, and the info is
    // "fscrypt", a NUL and HKDF_CONTEXT_KEY_IDENTIFIER.
    let fscrypt_info_hex = "667363727970740001";
    check(
        "SHA512",
        "00000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000",
        "",
        fscrypt_info_hex,
        "69d7f347a3ca7bfa3e0c1d84e476d050",
    );

    check(
        "SHA512",
        "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f202122232425262728292a2b2c2d2e2f303132333435363738393a3b3c3d3e3f",
        "",
        fscrypt_info_hex,
        "8699c2c53707405da5aba5ae4d8583c0",
    );

    check(
        "SHA512",
        "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f",
        "",
        fscrypt_info_hex,
        "37d7d76a59400083289c185526730d34",
    );

    check(
        "SHA512",
        "73797374656d642d686f6d6564207632207465737420766563746f72206b65790000000000000000000000000000000000000000000000000000000000000000",
        "",
        fscrypt_info_hex,
        "ab8550968fca25b08222de0ffb7b2986",
    );
}

/// The vectors are those of the GCM specification (test case 14) and of RFC 7914's authors for SHA-512.
#[test]
fn decryption_and_pbkdf2() {
    if !available() {
        return;
    }
    let mut tag = [0; 16];
    let gcm = "aes-256-gcm";
    let encrypted = openssl_aead_encrypt(gcm, &[0; 32], &[0; 12], &[0; 16], &mut tag).unwrap();
    assert_eq!(hexmem(&encrypted), "cea7403d4d606b6e074ec5d3baf39d18");
    assert_eq!(hexmem(tag), "d0d1c8a799996bf0265b98b5d48ab919");
    let decrypt = |key: &[u8], data: &[u8]| openssl_aead_decrypt(gcm, key, &[0; 12], data, &tag);
    assert_eq!(&*decrypt(&[0; 32], &encrypted).unwrap().unwrap(), &[0; 16]);
    assert!(decrypt(&[1; 32], &encrypted).unwrap().is_none());
    assert!(decrypt(&[0; 32], &[0; 16]).unwrap().is_none());

    assert_eq!(openssl_cipher_lengths("aes-256-xts"), Ok((64, 16)));
    assert_eq!(
        openssl_cipher_lengths("aes-256-none"),
        Err(Errno::EOPNOTSUPP)
    );
    let key: Vec<u8> = (0..64).collect();
    let encrypted = openssl_encrypt("aes-256-xts", &key, &[7; 16], b"more than one block").unwrap();
    let decrypted = openssl_decrypt("aes-256-xts", &key, &[7; 16], &encrypted).unwrap();
    assert_eq!(&*decrypted, b"more than one block");

    let derived = openssl_pbkdf2_hmac("SHA512", b"password", b"salt", 1, 64).unwrap();
    assert_eq!(
        hexmem(&*derived),
        "867f70cf1ade02cff3752599a3a53dc4af34c7a669815ae5d513554e1c8cf252\
         c02d470a285a0501bad999bfe943c08f050235d7d68b1da55e63f73b60a57fce"
    );
}

#[test]
fn openssl_cipher_test() {
    if !available() {
        return;
    }
    let check =
        |alg: &str, bits, mode: &str, key: &str, iv: &str, data: &[&[u8]], expected: &str| {
            let (key, iv, expected) = (hex(key), hex(iv), hex(expected));
            if data.len() < 2 {
                let data = data.first().copied().unwrap_or_default();
                assert_eq!(
                    openssl_cipher(alg, bits, mode, &key, &iv, data).unwrap(),
                    expected
                );
            }
            assert_eq!(
                openssl_cipher_many(alg, bits, mode, &key, &iv, data).unwrap(),
                expected
            );
        };
    let data: [&[u8]; 6] = [b"my", b" ", b"secret", b" ", b"text", b"!"];

    check(
        "aes",
        256,
        "cfb",
        "32c62bbaeb0decc5c874b8e0148f86475b5bb10a36f7078a75a6f11704c2f06a",
        "",
        &data,
        "bd4a46f8762bf4bef4430514aaec5e",
    );

    check(
        "aes",
        256,
        "cfb",
        "32c62bbaeb0decc5c874b8e0148f86475b5bb10a36f7078a75a6f11704c2f06a",
        "00000000000000000000000000000000",
        &data,
        "bd4a46f8762bf4bef4430514aaec5e",
    );

    check(
        "aes",
        256,
        "cfb",
        "32c62bbaeb0decc5c874b8e0148f86475b5bb10a36f7078a75a6f11704c2f06a",
        "9088fd5c4ad9b9419eced86283021a59",
        &data,
        "6dfbf8dc972f9a462ad7427a1fa41a",
    );

    check(
        "aes",
        256,
        "cfb",
        "32c62bbaeb0decc5c874b8e0148f86475b5bb10a36f7078a75a6f11704c2f06a",
        "",
        &data[2..3],
        "a35605f9763c",
    );

    check(
        "aes",
        256,
        "cfb",
        "32c62bbaeb0decc5c874b8e0148f86475b5bb10a36f7078a75a6f11704c2f06a",
        "",
        &[],
        "",
    );

    check(
        "aes",
        128,
        "cfb",
        "b8fe4b89f6f25dd58cadceb68c99d508",
        "",
        &data,
        "9c0fe3abb904ab419d950ae00c93a1",
    );

    check(
        "aes",
        128,
        "cfb",
        "b8fe4b89f6f25dd58cadceb68c99d508",
        "00000000000000000000000000000000",
        &data,
        "9c0fe3abb904ab419d950ae00c93a1",
    );

    check(
        "aes",
        128,
        "cfb",
        "b8fe4b89f6f25dd58cadceb68c99d508",
        "9088fd5c4ad9b9419eced86283021a59",
        &data,
        "e765617aceb1326f5309008c14f4e1",
    );

    check(
        "aes",
        128,
        "cfb",
        "b8fe4b89f6f25dd58cadceb68c99d508",
        "",
        &[],
        "",
    );

    check(
        "aes",
        128,
        "cfb",
        "b8fe4b89f6f25dd58cadceb68c99d508",
        "00000000000000000000000000000000",
        &[],
        "",
    );
    assert_eq!(
        openssl_cipher("aes", 128, "cfb", &[0; 15], &[], b"x"),
        Err(Errno::EINVAL)
    );
    assert_eq!(
        openssl_cipher("aes", 128, "cfb", &[0; 16], &[0; 15], b"x"),
        Err(Errno::EINVAL)
    );
    assert_eq!(
        openssl_cipher("aes", 129, "cfb", &[0; 32], &[], b"x"),
        Err(Errno::EOPNOTSUPP)
    );
}

#[test]
fn ec_key_of_a_token() {
    if !available() {
        return;
    }
    // prime256v1, by name
    let params = hex("06082a8648ce3d030107");
    let x = hex("8dd2eb3a38bda0ee5fa1bb1b9cb8d5ddcb0fd0e8d1e4b1a5a3c1f8f7e0a4b6c2");
    let key = ecc_pkey_new(NID_X9_62_PRIME256V1).unwrap();
    let (_, kx, ky) = ecc_pkey_to_curve_x_y(&key).unwrap();
    let point = [&[4][..], &kx, &ky].concat();
    let octets = crate::pkcs7::der::tlv(crate::pkcs7::der::OCTET_STRING, &point);
    let public = ecc_pkey_from_params_point(&params, &octets).unwrap();
    assert!(evp_pkey_eq(&key, &public));

    let compressed = ecc_point_compress(&params, &point).unwrap();
    assert_eq!(compressed, [&[2 + (ky[31] & 1)][..], &kx].concat());

    assert_eq!(
        ecc_pkey_from_params_point(&[], &octets).err(),
        Some(Errno::EINVAL)
    );
    // Without the OCTET STRING around it. A point of `key` will not do: its next byte may pass for a length, 0xff never does.
    let bare = [&[4, 0xff][..], &x, &x[1..]].concat();
    assert_eq!(
        ecc_pkey_from_params_point(&params, &bare).err(),
        Some(Errno::EINVAL)
    );
    // Not on the curve
    assert_eq!(
        ecc_point_compress(&params, &[&[4][..], &x, &x].concat()),
        Err(Errno::EINVAL)
    );
    assert_eq!(ecc_point_compress(b"x", &point), Err(Errno::EINVAL));
}

#[test]
fn ecc_ecdh_test() {
    if !available() {
        return;
    }
    let [a, b, c] = std::array::from_fn(|_| ecc_pkey_new(NID_X9_62_PRIME256V1).unwrap());
    let ecdh = |private: &Pkey, peer: &Pkey| ecc_ecdh(private, peer).unwrap();
    assert_eq!(ecdh(&a, &b)[..], ecdh(&b, &a)[..]);
    assert_eq!(ecdh(&a, &c)[..], ecdh(&c, &a)[..]);
    assert_ne!(ecdh(&a, &c)[..], ecdh(&a, &b)[..]);
}

#[test]
fn string_hashsum_test() {
    if !available() {
        return;
    }
    assert_eq!(
        string_hashsum("asdf", "SHA224").unwrap(),
        "7872a74bcbf298a1e77d507cd95d4f8d96131cbbd4cdfc571e776c8a"
    );
    assert_eq!(
        string_hashsum("asdf", "SHA256").unwrap(),
        "f0e4c2f76c58916ec258f246851bea091d14d4247a2fc3e18694461b1816e13b"
    );
    assert_eq!(
        string_hashsum("", "SHA224").unwrap(),
        "d14a028c2a3a2bc9476102bb288234c415a2b01f828ea62ac5b3e42f"
    );
    assert_eq!(
        string_hashsum("", "SHA256").unwrap(),
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
}

/// Password and salt of RFC 9106, Section 5.3, but no secret and no associated data: what
/// `openssl kdf` calculates.
#[test]
fn kdf_argon2id_derive_test() {
    if !available() || !dlopen_libcrypto_has_argon2id() {
        return;
    }
    let p = Argon2IdParameters {
        memcost_bytes: 32 * 1024,
        iterations: 3,
        lanes: 4,
    };
    let derived = kdf_argon2id_derive(&[1; 32], &[2; 16], &p, 32).unwrap();
    assert_eq!(
        derived[..],
        hex("03aab965c12001c9d7d0d2de33192c0494b684bb148196d73c1df1acaf6d0c2e")
    );
    let p = Argon2IdParameters {
        memcost_bytes: 8 * 1024,
        iterations: 1,
        lanes: 1,
    };
    assert_eq!(
        kdf_argon2id_derive(b"password", b"somesalt", &p, 64)
            .unwrap()
            .len(),
        64
    );
    let p = Argon2IdParameters {
        memcost_bytes: u64::MAX,
        ..p
    };
    assert_eq!(
        kdf_argon2id_derive(b"password", b"somesalt", &p, 64).err(),
        Some(Errno::EINVAL)
    );
}

#[test]
fn sign_and_extract() {
    if !available() {
        return;
    }
    let ec = ecc_pkey_new(NID_X9_62_PRIME256V1).unwrap();
    let public = openssl_extract_public_key(&ec).unwrap();
    assert!(evp_pkey_eq(&ec, &public));
    assert!(!evp_pkey_eq(
        &ec,
        &ecc_pkey_new(NID_X9_62_PRIME256V1).unwrap()
    ));
    let sig = digest_and_sign(Some("SHA256"), &ec, b"some data").unwrap();
    assert!(verify(
        &public,
        &sig,
        &openssl_digest("SHA256", b"some data").unwrap()
    ));
    assert!(digest_and_sign(Some("SHA256"), &public, b"some data").is_err());
    assert_eq!(
        digest_and_sign(Some("nonsense"), &ec, b""),
        Err(Errno::EOPNOTSUPP)
    );

    let (_, x, y) = ecc_pkey_to_curve_x_y(&ec).unwrap();
    let point = [&[4], &x[..], &y].concat();
    assert_eq!(
        pubkey_fingerprint(&ec, "sha256").unwrap(),
        sha256_direct(point)
    );

    let ed25519 = Pkey::generate_ed25519().unwrap();
    assert_eq!(digest_and_sign(None, &ed25519, b"").unwrap().len(), 64);
    assert!(digest_and_sign(Some("SHA256"), &ed25519, b"").is_err());
    let read = Pkey::from_pem(&ed25519.to_pem().unwrap()).unwrap().unwrap();
    assert!(evp_pkey_eq(&ed25519, &read));
    assert!(Pkey::from_pem(b"nothing").unwrap().is_none());
    assert_eq!(
        pkey_generate_volume_keys(&ed25519, None).err(),
        Some(Errno::EOPNOTSUPP)
    );
    assert_eq!(rsa_pkey_to_suitable_key_size(&ed25519), Err(Errno::EBADMSG));
}

const CERTIFICATE: &str = "\
-----BEGIN CERTIFICATE-----\n\
MIIBQTCB6aADAgECAhQyBYKcwyzeP5z9pX+cNaOZp7pUsDAKBggqhkjOPQQDAjAP\n\
MQ0wCwYDVQQDDAR0ZXN0MCAXDTI2MTIyNjIxNTYxNloYDzIxMjYxMjAyMjE1NjE2\n\
WjAPMQ0wCwYDVQQDDAR0ZXN0MFkwEwYHKoZIzj0CAQYIKoZIzj0DAQcDQgAERcjR\n\
8br/WXKa9qoAfRgqPbRmGz343JVCsSNvjQXEC3F1U8/b83SrP0/0WRQ/cwatHB97\n\
urPUkmHd5Hwj9tNMj6MhMB8wHQYDVR0OBBYEFKast012wPtlDsm6Pp4tS1GqHZZE\n\
MAoGCCqGSM49BAMCA0cAMEQCIAlzm7qNA9ToYWznpAwV6fMl+gJQpbwJGudebq+u\n\
SjhuAiACM9Gl2DEIvGEC5jLjCrCfHKFbm6Da6UGNJFmtYimNWg==\n\
-----END CERTIFICATE-----\n\
";

#[test]
fn certificate() {
    if !available() {
        return;
    }
    let dir = std::env::temp_dir().join(format!("test-crypto-util-cert-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let path = dir.join("cert.pem").into_os_string().into_string().unwrap();
    std::fs::write(&path, CERTIFICATE).unwrap();

    let certificate = openssl_load_x509_certificate(&CertificateSource::default(), &path).unwrap();
    // What `openssl x509 -fingerprint -sha256` prints
    let fingerprint = hex("350e9d1f0954f010f257cff3a673909c13b254a1a20f4ca045cfd5a24ffcb485");
    assert_eq!(x509_fingerprint(&certificate).unwrap()[..], fingerprint);

    let source = parse_openssl_certificate_source_argument("provider:default").unwrap();
    let provided = openssl_load_x509_certificate(&source, &format!("file:{path}")).unwrap();
    assert_eq!(x509_fingerprint(&provided).unwrap()[..], fingerprint);
    let missing = openssl_load_x509_certificate(&source, &format!("file:{path}.missing"));
    assert_eq!(missing.err(), Some(Errno::ENOENT));

    let mut der = x509_to_der(&certificate, LOG_DEBUG).unwrap();
    der.push(0);
    let parsed = x509_from_der(&der).unwrap();
    assert_eq!(x509_fingerprint(&parsed).unwrap()[..], fingerprint);
    assert_eq!(x509_from_der(&der[1..]).err(), Some(Errno::EBADMSG));

    let public = x509_get_pubkey(&certificate).unwrap();
    assert!(evp_pkey_eq(&public, &x509_get_pubkey(&parsed).unwrap()));
    assert_eq!(
        ecc_pkey_to_curve_x_y(&public).unwrap().0,
        NID_X9_62_PRIME256V1
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn rsa_oaep() {
    if !available() {
        return;
    }
    let private = Pkey::from_pem(&rsa_pkey_new()).unwrap().unwrap();
    let public = openssl_extract_public_key(&private).unwrap();
    let encrypted = rsa_oaep_encrypt_bytes(&public, "sha256", Some("DUPLICATE"), b"seed").unwrap();
    let decrypt = |label| rsa_oaep_decrypt(&private, "sha256", label, &encrypted);
    assert_eq!(decrypt(Some(b"DUPLICATE\0")).unwrap(), b"seed");
    assert!(decrypt(Some(b"DUPLICATE")).is_none());
    assert!(decrypt(None).is_none());
    let with = |digest_alg, label| rsa_oaep_encrypt_bytes(&public, digest_alg, label, b"seed");
    assert_eq!(with("sha256", Some("DUPLICATE\0")), Err(Errno::EINVAL));
    assert_eq!(with("nonsense", None), Err(Errno::EOPNOTSUPP));
    assert_eq!(
        rsa_oaep_decrypt(&private, "sha1", None, &with("sha1", None).unwrap()).unwrap(),
        b"seed"
    );
}

#[test]
fn volume_keys() {
    if !available() {
        return;
    }
    let private = Pkey::from_pem(&rsa_pkey_new()).unwrap().unwrap();
    for (alg, used) in [(None, "sha1"), (Some("SHA256"), "sha256")] {
        let (key, saved) = pkey_generate_volume_keys(&private, alg).unwrap();
        assert_eq!(key.len(), 2048 / 8 / 2);
        assert_eq!(
            rsa_oaep_decrypt(&private, used, None, &saved).unwrap(),
            key[..]
        );
    }

    let private = ecc_pkey_new(NID_SECP384R1).unwrap();
    let (key, saved) = pkey_generate_volume_keys(&private, None).unwrap();
    assert_eq!((saved[0], saved.len()), (4, 1 + 2 * 48));
    let peer = ecc_pkey_from_curve_x_y(NID_SECP384R1, &saved[1..49], &saved[49..]).unwrap();
    assert_eq!(ecc_ecdh(&private, &peer).unwrap()[..], key[..]);
}
