//! `src/journal/journald-rate-limit.c`

use indexmap::IndexMap;
use sd_basic::time::{Usec, now, usec_add};

const POOLS_MAX: usize = 5;
const GROUPS_MAX: usize = 2047;

/// Of each priority from emergency to debug
const PRIORITY_MAP: [usize; 8] = [0, 0, 0, 1, 2, 3, 3, 4];

#[derive(Clone, Copy, Debug, Default)]
struct JournalRateLimitPool {
    begin: Usec,
    num: u32,
    suppressed: u32,
}

#[derive(Debug)]
pub struct JournalRateLimitGroup {
    /// To know when the group expires
    interval: Usec,
    pools: [JournalRateLimitPool; POOLS_MAX],
}

/// By name, in the order of their creation
pub type JournalRateLimitGroups = IndexMap<String, JournalRateLimitGroup>;

impl JournalRateLimitGroup {
    fn expired(&self, ts: Usec) -> bool {
        self.pools
            .iter()
            .all(|p| usec_add(p.begin, self.interval) < ts)
    }
}

/// Makes room for at least one new item, but drops all expired items too.
fn journal_ratelimit_vacuum(groups_by_id: &mut JournalRateLimitGroups, ts: Usec) {
    while groups_by_id.len() >= GROUPS_MAX {
        groups_by_id.shift_remove_index(0);
    }
    while groups_by_id.first().is_some_and(|(_, g)| g.expired(ts)) {
        groups_by_id.shift_remove_index(0);
    }
}

/// Modulates the burst rate a bit with the amount of available disk space: 1 time the rate up to 1 MB,
/// 2 times at 16 MB, 3 times at 256 MB, and so on.
fn burst_modulate(burst: u32, available: u64) -> u32 {
    let k = available.checked_ilog2().unwrap_or(0);
    if k <= 20 {
        burst
    } else {
        burst.wrapping_mul(k - 16) / 4
    }
}

/// `None` if the message is to be suppressed, and how many messages were dropped before it if not.
pub fn journal_ratelimit_test(
    groups_by_id: &mut JournalRateLimitGroups,
    id: &str,
    rl_interval: Usec,
    rl_burst: u32,
    priority: i32,
    available: u64,
) -> Option<u32> {
    let ts = now(libc::CLOCK_MONOTONIC);

    if !groups_by_id.contains_key(id) {
        journal_ratelimit_vacuum(groups_by_id, ts);
        groups_by_id.insert(
            id.to_owned(),
            JournalRateLimitGroup {
                interval: rl_interval,
                pools: Default::default(),
            },
        );
    }
    let g = &mut groups_by_id[id];
    g.interval = rl_interval;

    if rl_interval == 0 || rl_burst == 0 {
        return Some(0);
    }

    let burst = burst_modulate(rl_burst, available);
    let p = &mut g.pools[PRIORITY_MAP[priority as usize]];

    if p.begin == 0 {
        *p = JournalRateLimitPool {
            begin: ts,
            num: 1,
            suppressed: 0,
        };
        return Some(0);
    }
    if usec_add(p.begin, rl_interval) < ts {
        let suppressed = p.suppressed;
        *p = JournalRateLimitPool {
            begin: ts,
            num: 1,
            suppressed: 0,
        };
        return Some(suppressed);
    }
    if p.num < burst {
        p.num += 1;
        return Some(0);
    }
    p.suppressed += 1;
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use sd_basic::log::{LOG_DEBUG, LOG_INFO};
    use sd_basic::time::{USEC_PER_SEC, usleep_safe};

    #[test]
    fn journal_ratelimit() {
        let mut rl = JournalRateLimitGroups::new();
        // The return value of C: 0 for suppressed
        let mut test = |id, interval: Usec, priority| {
            journal_ratelimit_test(&mut rl, id, interval * USEC_PER_SEC, 10, priority, 0)
                .map_or(0, |n| n + 1)
        };

        for i in 0..20 {
            assert_eq!(test("hoge", 1, LOG_DEBUG), u32::from(i < 10));
            assert_eq!(test("foo", 10, LOG_DEBUG), u32::from(i < 10));
        }

        // Another group of priorities
        assert_eq!(test("hoge", 1, LOG_INFO), 1);
        assert_eq!(test("foo", 10, LOG_INFO), 1);
        assert_eq!(test("hoge", 1, LOG_DEBUG), 0);
        assert_eq!(test("foo", 10, LOG_DEBUG), 0);
        assert_eq!(test("quux", 1, LOG_DEBUG), 1);

        usleep_safe(USEC_PER_SEC).unwrap();

        assert_eq!(test("hoge", 1, LOG_DEBUG), 1 + 11);
        assert_eq!(test("foo", 10, LOG_DEBUG), 0);

        assert_eq!(test("hoge", 1, LOG_INFO), 1);
        assert_eq!(test("foo", 10, LOG_INFO), 1);
        assert_eq!(test("quux", 1, LOG_DEBUG), 1);
    }

    #[test]
    fn burst_grows_with_the_space() {
        assert_eq!(burst_modulate(100, 1 << 20), 100);
        assert_eq!(burst_modulate(100, 16 << 20), 200);
        assert_eq!(burst_modulate(100, 4 << 30), 400);
        assert_eq!(burst_modulate(100, 0), 100);
    }
}
