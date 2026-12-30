use super::*;

fn request(
    kind: &std::ffi::CStr,
    iterations: u32,
    memory: u32,
    threads: u32,
    flags: u32,
) -> PbkdfType {
    PbkdfType {
        kind: kind.to_owned(),
        hash: c"sha256".to_owned(),
        time_ms: 0,
        iterations,
        max_memory_kb: memory,
        parallel_threads: threads,
        flags,
    }
}

#[test]
fn what_is_allowed() {
    let ok = |kind, iterations, memory, threads, flags| {
        Pbkdf::new(&request(kind, iterations, memory, threads, flags), false).is_ok()
    };
    let no = CRYPT_PBKDF_NO_BENCHMARK;
    assert!(ok(c"pbkdf2", 1000, 0, 0, no));
    assert!(!ok(c"pbkdf2", 999, 0, 0, no));
    assert!(!ok(c"pbkdf2", 0, 0, 0, no));
    assert!(ok(c"argon2id", 4, 32, 1, no));
    assert!(!ok(c"argon2id", 3, 32, 1, no));
    assert!(!ok(c"argon2id", 4, 31, 1, no));
    assert!(!ok(c"argon2i", 4, 32, 5, no));
    assert!(!ok(c"argon2i", 4, 32, 0, no));
    assert!(!ok(c"argon2i", 4, 5 << 20, 1, no));
    assert!(!ok(c"scrypt", 1000, 0, 0, no));
    assert!(!ok(c"pbkdf2", 0, 0, 0, 0));
    assert!(!ok(c"pbkdf2", 1000, 32, 1, no));
    let argon = request(c"argon2id", 4, 32, 1, no);
    assert!(Pbkdf::new(&argon, true).is_err(), "LUKS1 does not have it");
}

#[test]
fn costs_that_are_given() {
    let mut p = Pbkdf::new(
        &request(c"argon2id", 5, 64, 1, CRYPT_PBKDF_NO_BENCHMARK),
        false,
    )
    .unwrap();
    let costs = Costs {
        iterations: 5,
        memory_kb: 64,
        threads: 1,
    };
    assert_eq!(p.costs(32), Ok(costs));
    let key = costs.derive(&p, b"pass", b"saltsalt", 32).unwrap();
    let cost = Argon2Cost {
        iterations: 5,
        memory_kb: 64,
        threads: 1,
    };
    assert_eq!(argon2(true, b"pass", b"saltsalt", cost, 32).unwrap(), key);
}

/// A machine on which the time is exactly what one would think
#[test]
fn a_benchmark_that_ends() {
    let limits = Limits {
        min_time: 4,
        min_memory: 65536,
        max_memory: 1 << 20,
    };
    // How many kilobytes a machine works through in a millisecond
    for speed in [1u64, 10, 100, 1000, 3000, 100_000] {
        let measure =
            |time: u32, memory: u32| Ok((u64::from(time) * u64::from(memory) / speed) as u32);
        let (time, memory) = argon2_benchmark(limits, 2000, measure).unwrap();
        assert!(
            time >= 4 && (65536..=1 << 20).contains(&memory),
            "{speed}: {time} {memory}"
        );
        let ms = u64::from(time) * u64::from(memory) / speed;
        let least = 4 * 65536 / speed;
        assert!(
            ms == least || (1500..2300).contains(&ms),
            "{speed}: {ms} ms"
        );
    }
    // One that is never the same
    let mut n = 0;
    let odd = argon2_benchmark(limits, 2000, |_, _| {
        n += 1;
        Ok(if n % 2 == 0 { 300 } else { 9000 })
    });
    assert!(odd.is_ok() && n < 50);
    assert_eq!(
        argon2_benchmark(limits, 0, |_, _| Ok(1)),
        Err(Errno::EINVAL)
    );
    let failing = |_, _| Err(Errno::ENOMEM);
    assert_eq!(argon2_benchmark(limits, 100, failing), Err(Errno::ENOMEM));
}

#[test]
fn iterations() {
    assert!(pbkdf2_iterations(Hash::Sha256, 32, 125).unwrap() > 100);
}
