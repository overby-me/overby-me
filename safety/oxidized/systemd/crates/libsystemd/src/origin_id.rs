//! `src/basic/origin-id.h`: an object may only be used by the library that made it, since a program can have several copies of it, and not
//! by a child after fork().

use std::sync::OnceLock;

use sd_basic::process_util::getpid_cached;
use sd_basic::random_util::random_u64;

/// To be stored in a new object, and compared whenever it is used.
pub(crate) fn origin_id_query() -> u64 {
    static ORIGIN_ID: OnceLock<u64> = OnceLock::new();
    *ORIGIN_ID.get_or_init(random_u64) ^ u64::from(getpid_cached().cast_unsigned())
}
