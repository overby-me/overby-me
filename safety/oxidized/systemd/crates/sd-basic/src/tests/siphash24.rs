use super::*;

const RESULT: u64 = 0xa129_ca61_49be_45e5;

#[test]
fn reference_vector() {
    // https://131002.net/siphash/siphash.pdf, Appendix A
    let input: [u8; 15] = std::array::from_fn(|i| i as u8);
    let key: [u8; 16] = std::array::from_fn(|i| i as u8);
    assert_eq!(siphash24(input, &key), RESULT);

    let mut state = Siphash::new(&key);
    assert_eq!(
        state.v,
        [
            0x7469_6861_7371_6475,
            0x6b61_7f6d_656e_6665,
            0x6b7f_6261_6d67_7361,
            0x7b6b_696e_727e_6c7b
        ]
    );
    state.compress(input);
    assert_eq!(
        state.v,
        [
            0x4a01_7198_de0a_59e0,
            0x0d52_f6f6_2a4f_59a4,
            0x634c_b357_7b01_fd3d,
            0xa522_4d6f_55c7_d9c8
        ]
    );
    assert_eq!(state.finalize(), RESULT);
    assert_eq!(
        state.v,
        [
            0xf6bc_d538_93fe_cff1,
            0x54b9_964c_7ea0_d937,
            0x1b38_329c_099b_b55a,
            0x1814_bb89_ad7b_e679
        ]
    );
}

#[test]
fn chunks_do_not_matter() {
    let input: [u8; 15] = std::array::from_fn(|i| i as u8);
    let key: [u8; 16] = std::array::from_fn(|i| i as u8);
    for i in 0..input.len() {
        for j in i..input.len() {
            let mut state = Siphash::new(&key);
            state.compress(&input[..i]);
            state.compress(&input[i..j]);
            state.compress(&input[j..]);
            assert_eq!(state.finalize(), RESULT);
        }
    }
}

#[test]
fn string_includes_nul() {
    let key = [7; 16];
    assert_eq!(siphash24_string("foo", &key), siphash24(b"foo\0", &key));
}
