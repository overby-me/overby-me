use std::sync::OnceLock;

pub fn mac_tomoyo_use() -> bool {
    static CACHED: OnceLock<bool> = OnceLock::new();
    *CACHED.get_or_init(|| std::path::Path::new("/sys/kernel/security/tomoyo/version").exists())
}
