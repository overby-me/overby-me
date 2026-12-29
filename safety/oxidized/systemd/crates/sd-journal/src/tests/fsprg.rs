use sd_basic::hexdecoct::unhexmem;
use sd_basic::hmac::hmac_sha256;

use super::*;

/// The vectors of upstream's test-fsprg.c, for epochs 0 to 3.
fn expected(kind: &str) -> Vec<Vec<u8>> {
    let lines = include_str!("fsprg.txt").lines();
    lines
        .filter_map(|l| l.strip_prefix(kind)?.strip_prefix(' '))
        .map(|h| unhexmem(h).unwrap())
        .collect()
}

const SEED: [u8; FSPRG_RECOMMENDED_SEEDLEN] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11];

fn generate(secpar: u16, epoch: u64, seed: &[u8]) -> Result<Vec<u8>> {
    let mut state = vec![0; fsprg_state_size(secpar)];
    fsprg_generate_state(secpar, epoch, seed, &mut state).map(|()| state)
}

#[test]
fn fsprg() {
    let (states, keys) = (expected("state"), expected("key"));
    assert_eq!((states.len(), keys.len()), (4, 4));

    let mut evolved = Vec::new();
    for i in 0..6 {
        let state = generate(FSPRG_RECOMMENDED_SECPAR, i, &SEED).unwrap();
        if let Some(e) = states.get(i as usize) {
            assert!(state == *e, "epoch {i}");
            let mut key = [0; 32];
            fsprg_get_key(&state, &mut key).unwrap();
            assert_eq!(key.to_vec(), keys[i as usize]);
        }
        assert_eq!(fsprg_get_epoch(&state), Ok(i));

        if i == 0 {
            evolved = state;
        } else {
            fsprg_evolve(&mut evolved).unwrap();
            assert!(evolved == state, "epoch {i}");
        }
    }
}

#[test]
fn hmac() {
    let mut state = expected("state").swap_remove(0);
    for (i, tag) in expected("tag").into_iter().enumerate() {
        let mut key = [0; 32];
        fsprg_get_key(&state, &mut key).unwrap();
        let data = format!("dummy data: {i}, hoge hoge hoge hoge hoge");
        assert_eq!(hmac_sha256(key, data).to_vec(), tag);
        fsprg_evolve(&mut state).unwrap();
    }
}

#[test]
fn seek_is_repeated_evolution() {
    let mut n = 0;
    for secpar in [16, 32, 48, 128, 256, 272] {
        for seed in 0..40u8 {
            // Small ones may overflow, or have p == q.
            let Ok(mut state) = generate(secpar, 0, &[seed]) else {
                continue;
            };
            n += 1;
            for epoch in 1..30 {
                fsprg_evolve(&mut state).unwrap();
                match generate(secpar, epoch, &[seed]) {
                    Ok(s) => assert!(s == state, "{secpar} {seed} {epoch}"),
                    Err(e) => assert!(secpar == 16 && e == Errno::EIO),
                }
            }
        }
    }
    assert!(n > 200, "{n}");
}

#[test]
fn invalid() {
    for secpar in [0, 8, 24, 1537, 16400] {
        assert!(!fsprg_secpar_is_valid(secpar));
        assert_eq!(
            fsprg_generate_state(secpar, 0, &SEED, &mut [0; 16]),
            Err(Errno::EINVAL)
        );
    }
    assert_eq!(fsprg_get_epoch(b""), Err(Errno::EBADMSG));
    assert_eq!(fsprg_get_epoch(&[0xff; 394]), Err(Errno::EBADMSG));
    assert_eq!(
        fsprg_evolve(&mut vec![0; fsprg_state_size(16)]),
        Err(Errno::EIO)
    );
}
