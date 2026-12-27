use std::io::Write;

use sd_basic::tmpfile_util::mkdtemp_malloc;
use sd_tpm2::tss::hash::hash;

use super::*;
use crate::event_log::event_log_load_and_process_components;

/// A directory that is removed when dropped.
struct TempDir(String);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// PCRs and what is measured into them
type Variant<'a> = &'a [(u32, &'a str)];

fn components(list: &[(&str, &[Variant<'_>])]) -> (TempDir, Args) {
    let dir = mkdtemp_malloc(Some("/tmp/test-pcrlock.XXXXXX")).unwrap();
    for (id, variants) in list {
        let d = format!("{dir}/{id}.pcrlock.d");
        std::fs::create_dir(&d).unwrap();
        for (i, records) in variants.iter().enumerate() {
            let record = |(pcr, data): &(u32, &str)| {
                let digest = hexmem(hash(TPM2_ALG_SHA256, &[data.as_bytes()]).unwrap());
                format!(r#"{{"pcr":{pcr},"digests":[{{"hashAlg":"sha256","digest":"{digest}"}}]}}"#)
            };
            let records: Vec<String> = records.iter().map(record).collect();
            let mut f = std::fs::File::create(format!("{d}/{i}.pcrlock")).unwrap();
            write!(f, r#"{{"records":[{}]}}"#, records.join(",")).unwrap();
        }
    }
    let mut args = crate::parse_argv(vec!["systemd-pcrlock".into(), "--location=".into()])
        .unwrap()
        .unwrap();
    args.components = vec![dir.clone()];
    (TempDir(dir), args)
}

fn pcr_after(measured: &[&str]) -> Vec<u8> {
    measured.iter().fold(vec![0; 32], |v, data| {
        let digest = hash(TPM2_ALG_SHA256, &[data.as_bytes()]).unwrap();
        hash(TPM2_ALG_SHA256, &[&v, &digest]).unwrap()
    })
}

fn predict(args: &Args, pcr: u32) -> Vec<Vec<u8>> {
    let el = event_log_load_and_process_components(args).unwrap();
    let mut context = Tpm2PCRPrediction {
        pcrs: 1 << pcr,
        ..Tpm2PCRPrediction::default()
    };
    tpm2_pcr_prediction_run(args, &el, &mut context).unwrap();
    context.results[pcr as usize]
        .iter()
        .map(|r| r.get_hash(TPM2_ALG_SHA256).unwrap().clone())
        .collect()
}

#[test]
fn all_combinations_in_order() {
    let (_dir, args) = components(&[
        ("100-a", &[&[(1, "a0")], &[(1, "a1"), (2, "x")]]),
        ("200-b", &[&[], &[(1, "b1")]]),
        ("300-c", &[&[(1, "c")]]),
    ]);
    let expected: Vec<_> = [
        &["a0", "c"][..],
        &["a0", "b1", "c"],
        &["a1", "c"],
        &["a1", "b1", "c"],
    ]
    .map(pcr_after)
    .to_vec();
    assert_eq!(predict(&args, 1), expected);
    // The same value more than once is one result.
    assert_eq!(predict(&args, 2), [pcr_after(&[]), pcr_after(&["x"])]);
    assert_eq!(predict(&args, 3), [pcr_after(&[])]);
}

/// Between the locations the value before each component is a result as well.
#[test]
fn window_of_locations() {
    let (_dir, mut args) = components(&[
        ("100-a", &[&[(1, "a")]]),
        ("200-b", &[&[(1, "b")]]),
        ("300-c", &[&[(1, "c")]]),
    ]);
    let mut at = |start: &str, end: &str| {
        args.location_start = Some(start.into());
        args.location_end = Some(end.into());
        predict(&args, 1)
    };
    assert_eq!(
        at("150-", "250-"),
        [pcr_after(&["a"]), pcr_after(&["a", "b"])]
    );
    assert_eq!(at("100-", "100-"), [pcr_after(&[])]);
    assert_eq!(at("000-", "000-"), [pcr_after(&[])]);
    assert_eq!(
        at("250-", "999-"),
        [pcr_after(&["a", "b"]), pcr_after(&["a", "b", "c"])]
    );
}

/// 2^60 combinations, but few values.
#[test]
fn many_combinations() {
    let names: Vec<String> = (100..160).map(|i| format!("{i}-x")).collect();
    let variants: &[Variant<'_>] = &[&[(2, "y")], &[(3, "z")]];
    let list: Vec<_> = names.iter().map(|n| (n.as_str(), variants)).collect();
    let (_dir, args) = components(&list);
    assert_eq!(predict(&args, 1).len(), 1);
    assert_eq!(predict(&args, 2).len(), 61);
}

#[test]
fn default_mask() {
    // Not PCR 12, where the policy itself is measured
    assert_eq!(
        pcrs_in_mask(DEFAULT_PCR_MASK).collect::<Vec<_>>(),
        [0, 1, 2, 3, 4, 5, 7, 11, 13, 14, 15]
    );
}
