//! `src/udev/udev-builtin-kmod.c`

use std::cell::RefCell;
use std::time::SystemTime;

use nix::sys::utsname::uname;
use sd_basic::module_util::{KmodCtx, module_load_and_warn, module_setup_context, modules_dirname};
use sd_basic::{Errno, Result, log_debug, log_error_errno};
use sd_device::{log_device_debug, log_device_warning, log_device_warning_errno};

use crate::udev_builtin::UdevBuiltin;
use crate::udev_def::EventMode;
use crate::udev_event::UdevEvent;

/// What `kmod_validate_resources()` looks at.
const INDEX_FILES: [&str; 6] = [
    "modules.dep",
    "modules.alias",
    "modules.softdep",
    "modules.symbols",
    "modules.builtin",
    "modules.builtin.modinfo",
];
const CONFIG_DIRS: [&str; 5] = [
    "/etc/modprobe.d",
    "/run/modprobe.d",
    "/usr/local/lib/modprobe.d",
    "/usr/lib/modprobe.d",
    "/lib/modprobe.d",
];

struct Context {
    kmod: KmodCtx,
    stamps: Vec<Option<SystemTime>>,
}

thread_local! {
    static CTX: RefCell<Option<Context>> = const { RefCell::new(None) };
}

fn stamps() -> Vec<Option<SystemTime>> {
    let release = uname()
        .map(|u| u.release().to_string_lossy().into_owned())
        .unwrap_or_default();
    let dirname = modules_dirname(&release);
    let index = INDEX_FILES.iter().map(|f| format!("{dirname}/{f}"));
    index
        .chain(CONFIG_DIRS.map(str::to_owned))
        .map(|path| std::fs::metadata(path).and_then(|m| m.modified()).ok())
        .collect()
}

fn builtin_kmod(event: &mut UdevEvent, argv: &[String]) -> Result {
    let dev = &event.dev;
    if event.event_mode != EventMode::UdevWorker {
        log_device_debug!(
            dev,
            "Running in test mode, skipping execution of 'kmod' builtin command."
        );
        return Ok(());
    }
    CTX.with_borrow(|ctx| {
        let Some(ctx) = ctx else { return Ok(()) };
        if argv.get(1).map(String::as_str) != Some("load") {
            log_device_warning!(dev, "{}: expected: load [module…]", argv[0]);
            return Err(Errno::EINVAL);
        }
        if argv.len() > 2 {
            for module in &argv[2..] {
                let _ = module_load_and_warn(&ctx.kmod, module, false);
            }
            return Ok(());
        }
        let modalias = dev.property_value("MODALIAS").map_err(|e| {
            log_device_warning_errno!(dev, e, "Failed to read property \"MODALIAS\"")
        })?;
        let _ = module_load_and_warn(&ctx.kmod, &modalias, false);
        Ok(())
    })
}

fn builtin_kmod_init() {
    if CTX.with_borrow(Option::is_some) {
        return;
    }
    // Before reading, so that a change in the meantime is noticed.
    let stamps = stamps();
    match module_setup_context() {
        Err(e) => {
            log_error_errno!(e, "Failed to initialize libkmod context");
        }
        Ok(kmod) => {
            CTX.set(Some(Context { kmod, stamps }));
            log_debug!("Loaded kernel module index.");
        }
    }
}

fn builtin_kmod_exit() {
    if CTX.take().is_some() {
        log_debug!("Unloaded kernel module index.");
    }
}

fn builtin_kmod_should_reload() -> bool {
    let is_outdated = CTX.with_borrow(|ctx| ctx.as_ref().is_some_and(|c| c.stamps != stamps()));
    if is_outdated {
        log_debug!("Kernel module index needs reloading.");
    }
    is_outdated
}

pub const UDEV_BUILTIN_KMOD: UdevBuiltin = UdevBuiltin {
    name: "kmod",
    cmd: builtin_kmod,
    help: "Kernel module loader",
    init: Some(builtin_kmod_init),
    exit: Some(builtin_kmod_exit),
    should_reload: Some(builtin_kmod_should_reload),
    run_once: false,
};
