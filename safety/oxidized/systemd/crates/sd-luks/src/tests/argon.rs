use sd_basic::hexdecoct::hexmem;

use super::*;

/// From the test vectors of the reference implementation, version 1.3
#[test]
fn argon2_of_the_reference() {
    let key = |id, iterations, memory_kb, threads| {
        let cost = Argon2Cost {
            iterations,
            memory_kb,
            threads,
        };
        hexmem(argon2(id, b"password", b"somesalt", cost, 32).unwrap())
    };
    assert_eq!(
        key(false, 2, 65536, 1),
        "c1628832147d9720c5bd1cfd61367078729f6dfb6f8fea9ff98158e0d7816ed0"
    );
    assert_eq!(
        key(true, 2, 65536, 1),
        "09316115d5cf24ed5a15a31a3ba326e5cf32edc24702987c02b6566f61913cf7"
    );
    assert_eq!(
        key(true, 2, 256, 2),
        "6d093c501fd5999645e0ea3bf620d7b8be7fd2db59c20d9fff9539da2bf57037"
    );
    let cost = Argon2Cost {
        iterations: 0,
        memory_kb: 1,
        threads: 1,
    };
    assert_eq!(
        argon2(true, b"p", b"somesalt", cost, 32),
        Err(Errno::EINVAL)
    );
}
