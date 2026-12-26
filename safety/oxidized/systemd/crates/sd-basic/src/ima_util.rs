use std::sync::OnceLock;

/// Whether the kernel measures files.
pub fn use_ima() -> bool {
    static CACHED: OnceLock<bool> = OnceLock::new();
    *CACHED.get_or_init(|| std::path::Path::new("/sys/kernel/security/ima/").exists())
}
