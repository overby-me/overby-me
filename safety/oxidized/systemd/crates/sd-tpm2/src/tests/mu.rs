use super::*;

/// A structure and what follows it. If there is one, it is the same after it was written again.
fn check<T: Marshal + Unmarshal>(data: &[u8]) {
    let mut r = Reader::new(data);
    if let Ok(v) = T::unmarshal(&mut r) {
        let bytes = v.to_bytes();
        let again = T::unmarshal(&mut Reader::new(&bytes)).unwrap();
        assert_eq!(again.to_bytes(), bytes);
    }
    let _ = unmarshal_2b::<T>(&mut Reader::new(data));
}

/// Structures that a TPM returns, or that are read from a file, such as a public key and a policy. The first byte says which one.
#[test]
#[ignore = "takes long"]
fn fuzz_tpm2_structures() {
    let ecc = [
        0x00, 0x23, 0x00, 0x0b, 0x00, 0x03, 0x00, 0x72, 0x00, 0x00, 0x00, 0x06, 0x00, 0x80, 0x00,
        0x43, 0x00, 0x10, 0x00, 0x03, 0x00, 0x10, 0x00, 0x02, 1, 2, 0x00, 0x02, 3, 4,
    ];
    let rsa = [
        0x00, 0x01, 0x00, 0x0b, 0x00, 0x03, 0x00, 0x72, 0x00, 0x00, 0x00, 0x10, 0x00, 0x14, 0x00,
        0x0b, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 1, 2,
    ];
    let attest = [
        &[
            0xff, 0x54, 0x43, 0x47, 0x80, 0x18, 0x00, 0x01, 7, 0x00, 0x02, 8, 9,
        ][..],
        &[0; 25],
        &[0, 0, 0, 1, 0x00, 0x0b, 3, 1, 2, 3, 0x00, 0x01, 5],
    ]
    .concat();
    let signature = [0x00, 0x18, 0x00, 0x0b, 0x00, 0x01, 1, 0x00, 0x01, 2];
    let pcrs = [0, 0, 0, 2, 0x00, 0x0b, 3, 1, 2, 3, 0x00, 0x04, 3, 1, 2, 3];
    let nv = [
        0x01, 0xc0, 0, 1, 0x00, 0x0b, 0, 4, 0, 4, 0x00, 0x00, 0x00, 0x08,
    ];
    let seeds: Vec<Vec<u8>> = [&ecc[..], &rsa, &attest, &signature, &pcrs, &nv]
        .iter()
        .flat_map(|s| (0..12).map(|kind| [&[kind], *s].concat()))
        .collect();
    fuzz_harness::Target::without_corpus("fuzz-tpm2-structures")
        .seeds(seeds)
        .run(|data| {
            let Some((kind, data)) = data.split_first() else {
                return;
            };
            match kind % 12 {
                0 => check::<TpmtHa>(data),
                1 => check::<TpmsPcrSelection>(data),
                2 => check::<TpmlPcrSelection>(data),
                3 => check::<TpmtSymDef>(data),
                4 => check::<TpmtScheme>(data),
                5 => check::<TpmsEccPoint>(data),
                6 => check::<TpmtPublic>(data),
                7 => check::<TpmsNvPublic>(data),
                8 => check::<TpmsContext>(data),
                9 => check::<TpmtTicket>(data),
                10 => check::<TpmtSignature>(data),
                _ => {
                    let _ = TpmsAttest::unmarshal(&mut Reader::new(data));
                    let _ = TpmuCapabilities::unmarshal(&mut Reader::new(data));
                }
            }
        });
}

/// `tpm2b_unmarshal_subtype_smaller_than_size` and `tpml_unmarshal_invalid_count` of tpm2-tss: they end up in messages, so they should be the same.
#[test]
fn return_codes() {
    let mut point = vec![0, 0x10, 0, 4, 1, 2, 3, 4, 0, 4, 5, 6, 7, 8, 0, 0, 0, 0];
    let read = |data: &[u8]| unmarshal_2b::<TpmsEccPoint>(&mut Reader::new(data));
    assert_eq!(read(&point), Err(Tss2Rc::MU_INSUFFICIENT_BUFFER));
    point[1] = 8;
    assert_eq!(read(&point), Err(Tss2Rc::MU_INSUFFICIENT_BUFFER));
    point[1] = 12;
    assert!(read(&point).is_ok());
    let too_many = TpmlPcrSelection::unmarshal(&mut Reader::new(&[0, 0, 0, 18]));
    assert_eq!(too_many, Err(Tss2Rc::SYS_MALFORMED_RESPONSE));
    let too_long = Reader::new(&[0, 65]).tpm2b(TPM2B_DIGEST_MAX);
    assert_eq!(too_long, Err(Tss2Rc::MU_INSUFFICIENT_BUFFER));
}
