//! Property-based round-trip tests for the codec.
//!
//! Each generator hands a random byte buffer to the chosen
//! container/preset combination and asserts that the decoded output
//! exactly equals the input. The shrinker is left at the proptest
//! defaults — failures will minimise to the smallest reproducer.

use oxidized_xz::check::Check;
use oxidized_xz::codec::{pack, unpack, unpack_all};
use oxidized_xz::container::{Packing, Unpacking};
use oxidized_xz::filter::parse_chain;
use oxidized_xz::options::Format;
use proptest::prelude::*;

/// Buffers up to ~32 KiB so each iteration finishes in well under a
/// second even at preset 9.
fn payload_strategy() -> impl Strategy<Value = Vec<u8>> {
    prop::collection::vec(any::<u8>(), 0..32 * 1024)
}

fn packed(data: &[u8], format: Format, chain: &str, threads: Option<usize>) -> Vec<u8> {
    let options = Packing {
        check: Check::Crc64,
        blocks: vec![(parse_chain(chain).unwrap(), 20_000)],
        threads,
        largest_block: 5_000,
    };
    let mut file = Vec::new();
    pack(data, &mut file, format, &options).unwrap();
    file
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 64,
        ..ProptestConfig::default()
    })]

    #[test]
    fn xz_unpacks_what_it_has_packed(data in payload_strategy(), level in 0u32..=4, has_threads: bool) {
        let file = packed(&data, Format::Xz, &level.to_string(), has_threads.then_some(3));
        prop_assert_eq!(unpack_all(&file).unwrap(), data);
    }

    #[test]
    fn lzma_unpacks_what_it_has_packed(data in payload_strategy(), level in 0u32..=4) {
        let file = packed(&data, Format::Lzma, &format!("lzma1:preset={level}"), None);
        prop_assert_eq!(unpack_all(&file).unwrap(), data);
    }

    #[test]
    fn filters_give_back_what_they_got(data in payload_strategy(), chain in prop::sample::select(vec![
        "x86 lzma2:preset=0", "arm64 delta:dist=3 lzma2:preset=0", "riscv lzma2:preset=0", "ia64 arm lzma1:preset=0",
    ])) {
        let file = packed(&data, Format::Raw, chain, None);
        let chain = parse_chain(chain).unwrap();
        let mut output = Vec::new();
        unpack(&file[..], &mut output, Format::Raw, &chain, false, &Unpacking::default()).unwrap();
        prop_assert_eq!(output, data);
    }

    #[test]
    fn garbage_never_makes_it_panic(garbage in prop::collection::vec(any::<u8>(), 0..1024)) {
        let _ = unpack_all(&garbage);
        for format in [Format::Lzma, Format::Lzip, Format::Raw] {
            let chain = parse_chain("arm lzma1").unwrap();
            let _ = unpack(&garbage[..], &mut Vec::new(), format, &chain, false, &Unpacking::default());
        }
    }
}
