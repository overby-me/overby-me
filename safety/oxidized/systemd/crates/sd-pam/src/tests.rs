use std::ffi::{c_int, c_void};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicU32, Ordering};

use sd_basic::pam_util::*;

use crate::Directories;
use crate::config::Services;

mod config;
mod linked;
mod linux_pam;
mod modules;
mod oracle;
mod transaction;

/// One that never says anything.
unsafe extern "C" fn no_conversation(
    _: c_int,
    _: *const *const PamMessage,
    _: *mut *mut PamResponse,
    _: *mut c_void,
) -> c_int {
    PAM_CONV_ERR
}

const CONV: PamConv = PamConv {
    conv: Some(no_conversation),
    appdata_ptr: std::ptr::null_mut(),
};

/// A directory with files, which goes away with this.
struct Files(PathBuf);

impl Files {
    fn new(files: &[(&str, &str)]) -> Self {
        static N: AtomicU32 = AtomicU32::new(0);
        let name = format!(
            "sd-pam-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        );
        let d = std::env::temp_dir().join(name);
        std::fs::create_dir_all(&d).unwrap();
        for (name, contents) in files {
            std::fs::write(d.join(name), contents).unwrap();
        }
        Self(d)
    }

    fn directories(&self) -> Directories {
        Directories {
            configuration: vec![self.0.clone()],
            file: None,
            modules: "/there/is/none".into(),
            settings: self.0.clone(),
            vendor: None,
            linked_in: false,
        }
    }
}

impl Drop for Files {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
