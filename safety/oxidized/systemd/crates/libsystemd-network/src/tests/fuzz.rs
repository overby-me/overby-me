//! Upstream's fuzz corpora, for tests that check that nothing panics. They are ignored unless asked for:
//! `FUZZ_CORPUS=.../test/fuzz cargo test -- --ignored fuzz`

/// The files of `$FUZZ_CORPUS/NAME`, and what they are after some random damage.
pub fn corpus(name: &str) -> Vec<Vec<u8>> {
    let dir = std::env::var("FUZZ_CORPUS").expect("$FUZZ_CORPUS is not set");
    let files: Vec<_> = std::fs::read_dir(format!("{dir}/{name}"))
        .unwrap()
        .map(|entry| std::fs::read(entry.unwrap().path()).unwrap())
        .collect();
    assert!(!files.is_empty());

    let mut seed = 1u32;
    let mut random = move |n: usize| {
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        (seed >> 8) as usize % n.max(1)
    };
    let mut all = files.clone();
    for file in files {
        for _ in 0..300 {
            let mut data = file.clone();
            for _ in 0..=random(4) {
                let i = random(data.len());
                if let Some(b) = data.get_mut(i) {
                    *b = [0, 1, 0xff, random(256) as u8][random(4)];
                }
            }
            if random(3) == 0 {
                data.truncate(random(data.len()));
            }
            all.push(data);
        }
    }
    all
}
