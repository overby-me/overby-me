//! `src/sysupdate/sysupdate-cache.c`: a cache for downloaded manifests. Very likely multiple transfers use the same
//! manifest URLs, which are downloaded only once within an invocation then.

use std::collections::HashMap;

use sd_basic::{Errno, Result};

const WEB_CACHE_ENTRIES_MAX: usize = 64;
const WEB_CACHE_ITEM_SIZE_MAX: usize = 64 * 1024 * 1024;

pub struct WebCacheItem {
    verified: bool,
    pub data: Vec<u8>,
}

/// By URL.
#[derive(Default)]
pub struct WebCache(HashMap<String, WebCacheItem>);

impl WebCache {
    /// `web_cache_add_item()`. Returns whether the item was not there yet.
    pub fn add_item(&mut self, url: &str, verified: bool, data: &[u8]) -> Result<bool> {
        if data.len() > WEB_CACHE_ITEM_SIZE_MAX {
            return Err(Errno::E2BIG);
        }
        if self.get_item(url, verified).is_some_and(|i| i.data == data) {
            return Ok(false);
        }
        if self.0.len() >= WEB_CACHE_ENTRIES_MAX + usize::from(self.0.contains_key(url)) {
            return Err(Errno::ENOSPC);
        }
        let item = WebCacheItem {
            verified,
            data: data.to_vec(),
        };
        self.0.insert(url.to_string(), item);
        Ok(true)
    }

    /// `web_cache_get_item()`
    pub fn get_item(&self, url: &str, verified: bool) -> Option<&WebCacheItem> {
        self.0.get(url).filter(|i| i.verified == verified)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn items_are_kept_apart_by_verification() {
        let mut c = WebCache::default();
        assert_eq!(c.add_item("http://x/", true, b"foo"), Ok(true));
        assert_eq!(c.add_item("http://x/", true, b"foo"), Ok(false));
        assert!(c.get_item("http://x/", false).is_none());
        assert_eq!(c.add_item("http://x/", false, b"bar"), Ok(true));
        assert!(c.get_item("http://x/", true).is_none());
        assert_eq!(c.get_item("http://x/", false).unwrap().data, b"bar");
    }

    #[test]
    fn a_full_cache_still_replaces() {
        let mut c = WebCache::default();
        for i in 0..WEB_CACHE_ENTRIES_MAX {
            assert_eq!(c.add_item(&format!("http://x/{i}"), true, b""), Ok(true));
        }
        assert_eq!(c.add_item("http://x/y", true, b""), Err(Errno::ENOSPC));
        assert_eq!(c.add_item("http://x/0", true, b"new"), Ok(true));
    }
}
