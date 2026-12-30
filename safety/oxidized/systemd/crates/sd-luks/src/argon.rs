//! The memory hard functions that LUKS2 has for passphrases, from the crate `argon2`.

use argon2::{Algorithm, Argon2, Block, Params, Version};
use sd_basic::memory_util::Erased;
use sd_basic::{Errno, Result, log_debug};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Argon2Cost {
    pub iterations: u32,
    pub memory_kb: u32,
    pub threads: u32,
}

/// Always in version 1.3. `ENOMEM` if there is not as much memory as they take.
pub fn argon2(
    id: bool,
    password: &[u8],
    salt: &[u8],
    cost: Argon2Cost,
    size: usize,
) -> Result<Erased> {
    let algorithm = if id {
        Algorithm::Argon2id
    } else {
        Algorithm::Argon2i
    };
    let params =
        Params::new(cost.memory_kb, cost.iterations, cost.threads, Some(size)).map_err(|e| {
            log_debug!("The costs of Argon2 are out of range: {e}");
            Errno::EINVAL
        })?;
    let mut memory: Vec<Block> = Vec::new();
    // An error instead of an abort. The header says how much this is.
    memory
        .try_reserve_exact(params.block_count())
        .map_err(|_e| Errno::ENOMEM)?;
    memory.resize(params.block_count(), Block::default());

    let mut key = Erased::from(vec![0; size]);
    let argon = Argon2::new(algorithm, Version::V0x13, params);
    // Threads of our own, that are gone afterwards: whoever calls this may fork.
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(cost.threads as usize)
        .build();
    let r = match &pool {
        Ok(pool) => pool.install(|| {
            argon.hash_password_into_with_memory(password, salt, &mut key, &mut memory[..])
        }),
        Err(_no_threads) => {
            argon.hash_password_into_with_memory(password, salt, &mut key, &mut memory[..])
        }
    };
    r.map_err(|e| {
        log_debug!("Argon2 failed: {e}");
        Errno::EINVAL
    })?;
    Ok(key)
}

#[cfg(test)]
#[path = "tests/argon.rs"]
mod tests;
