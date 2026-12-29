//! `src/bootctl/bootctl-unlink.c`

use std::collections::HashMap;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};

use nix::unistd::UnlinkatFlags;
use sd_basic::chase::{ChaseFlags, chase_and_accessat_full, chase_and_unlinkat};
use sd_basic::efi_loader::efi_loader_entry_name_valid;
use sd_basic::env_util::secure_getenv;
use sd_basic::fd_util::XAT_FDROOT;
use sd_basic::glob_util::fnmatch;
use sd_basic::id128::{Id128, errno_is_machine_id_unset, id128_get_machine_at};
use sd_basic::path_util::{path_extract_directory, path_join, path_startswith};
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_debug_errno_field, log_error_errno,
    log_error_errno_field, log_info, log_warning, log_warning_errno,
};
use sd_boot_shared::boot_entry::{BootEntryToken, BootEntryTokenType, boot_entry_token_ensure_at};
use sd_boot_shared::bootspec::{BootConfig, BootEntry, BootEntrySource};
use sd_boot_shared::find_esp::{BootPartition, find_esp_and_warn_at, find_xbootldr_and_warn_at};
use sd_shared::log_error_synthetic;
use sd_varlink::json::{self, DispatchField, Value, VariantType};
use sd_varlink::varlink_util::varlink_check_privileged_peer;
use sd_varlink::{Link, MethodFlags};

use crate::bootctl_util::gather;
use crate::bootspec_util::{boot_config_find_oldest_commit, boot_config_load_and_select};
use crate::root::{Root, RootParameter};
use crate::{Args, acquire_esp, acquire_xbootldr};

/// How many boot entries refer to a file.
pub type KnownFiles = HashMap<String, usize>;

fn boot_entry_files(e: &BootEntry) -> impl Iterator<Item = &str> {
    [&e.kernel, &e.efi, &e.uki]
        .into_iter()
        .flatten()
        .chain(&e.initrd)
        .chain(&e.device_tree)
        .chain(&e.device_tree_overlay)
        .chain(e.local_extras.iter().map(|x| &x.location))
        .map(String::as_str)
}

pub fn boot_config_count_known_files(config: &BootConfig, source: BootEntrySource) -> KnownFiles {
    let mut known_files = KnownFiles::new();
    for e in config.entries.iter().filter(|e| e.source == source) {
        for file in boot_entry_files(e) {
            *known_files.entry(file.to_owned()).or_default() += 1;
        }
    }
    known_files
}

/// Deletes a file, and its directory if that is empty then, unless another entry needs it.
fn unref_unlink_file(
    known_files: &mut KnownFiles,
    root_fd: BorrowedFd<'_>,
    path: &str,
    dry_run: bool,
) {
    if let Some(n) = known_files.get_mut(path) {
        *n -= 1;
        if *n > 0 {
            return;
        }
        known_files.remove(path);
    }

    let flags = ChaseFlags::PROHIBIT_SYMLINKS | ChaseFlags::TRIGGER_AUTOFS;
    if dry_run {
        let r = chase_and_accessat_full(
            root_fd,
            root_fd,
            path,
            flags | ChaseFlags::MUST_BE_REGULAR,
            libc::F_OK,
        );
        match r {
            Ok(resolved) => log_info!("Would remove '{resolved}'"),
            Err(e) => {
                log_warning_errno!(e, "Unable to determine whether '{path}' exists, ignoring");
            }
        }
        return;
    }

    match chase_and_unlinkat(root_fd, root_fd, path, flags, UnlinkatFlags::NoRemoveDir) {
        Ok(resolved) => log_info!("Removed '{resolved}'"),
        Err(Errno::ENOENT) => log_debug!("Resource '{path}' is already removed, skipping."),
        Err(e) => {
            log_warning_errno!(e, "Failed to remove '{path}', ignoring");
            return;
        }
    }
    match path_extract_directory(path) {
        Err(r) => {
            log_debug_errno_field!(
                r,
                "Failed to extract parent directory of '{path}', ignoring."
            );
        }
        Ok(parent) => {
            match chase_and_unlinkat(root_fd, root_fd, &parent, flags, UnlinkatFlags::RemoveDir) {
                Ok(resolved) => log_info!("Removed '{resolved}'."),
                Err(e @ (Errno::ENOTEMPTY | Errno::ENOENT)) => {
                    log_debug_errno!(e, "Failed to remove directory '{parent}', ignoring");
                }
                Err(e) => {
                    log_warning_errno!(e, "Failed to remove directory '{parent}', ignoring");
                }
            }
        }
    }
}

/// Deletes the file of an entry and the files that only this entry needs.
pub fn boot_entry_unlink(
    e: &BootEntry,
    root: &str,
    root_fd: BorrowedFd<'_>,
    known_files: &mut KnownFiles,
    dry_run: bool,
) -> Result {
    for file in boot_entry_files(e) {
        unref_unlink_file(known_files, root_fd, file, dry_run);
    }

    if dry_run {
        log_info!("Would remove \"{}\"", e.path);
        return Ok(());
    }
    let Some(p) = path_startswith(&e.path, root) else {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "File '{}' is not inside root '{root}', refusing.",
            e.path
        ));
    };
    let flags = ChaseFlags::PROHIBIT_SYMLINKS | ChaseFlags::TRIGGER_AUTOFS;
    match chase_and_unlinkat(root_fd, root_fd, p, flags, UnlinkatFlags::NoRemoveDir) {
        Ok(resolved) => log_info!("Removed '{resolved}'."),
        // An entry with several profiles is a single file.
        Err(Errno::ENOENT) => {}
        Err(error) => return Err(log_error_errno!(error, "Failed to remove \"{}\"", e.path)),
    }
    Ok(())
}

fn unlink_entry(
    config: &BootConfig,
    root: &str,
    root_fd: BorrowedFd<'_>,
    source: BootEntrySource,
    ids: &[String],
    dry_run: bool,
) -> Result {
    let mut known_files = boot_config_count_known_files(config, source);
    let mut ret = Ok(());
    let mut n_removed = 0;
    for id in ids {
        log_debug!("Unlinking '{id}'");
        let matches = |e: &BootEntry| e.source == source && fnmatch(id, &e.id, libc::FNM_CASEFOLD);
        let Some(idx) = config.entries.iter().position(matches) else {
            continue;
        };
        log_debug!("Index {idx}");

        if Some(idx) == config.default_entry {
            log_warning!("{id} is the default boot entry");
        }
        if Some(idx) == config.selected_entry {
            log_warning!("{id} is the selected boot entry");
        }
        let r = boot_entry_unlink(
            &config.entries[idx],
            root,
            root_fd,
            &mut known_files,
            dry_run,
        );
        if r.is_ok() {
            n_removed += 1;
        }
        gather(&mut ret, r);
    }
    if n_removed == 0 {
        log_info!("No matching entries found or removed.");
    }
    ret
}

/// A partition, with its path below the root.
struct UnlinkPlace {
    path: String,
    devid: libc::dev_t,
    fd: OwnedFd,
}

impl From<BootPartition> for UnlinkPlace {
    fn from(p: BootPartition) -> Self {
        Self {
            path: p.path,
            devid: p.devid,
            fd: p.fd,
        }
    }
}

struct UnlinkContext {
    root: Root,
    entry_token: BootEntryToken,
    esp: Option<UnlinkPlace>,
    xbootldr: Option<UnlinkPlace>,
}

fn unlink_context_from_cmdline(args: &mut Args) -> Result<UnlinkContext> {
    let root = Root::from_cmdline(args)?;
    let esp = match acquire_esp(args, Some(false), false) {
        Err(Errno::ENOKEY) => None,
        r => Some(root.strip("ESP", r?)?),
    };
    let xbootldr = match acquire_xbootldr(args, Some(false)) {
        Err(Errno::ENOKEY) => None,
        r => r?.map(|p| root.strip("XBOOTLDR", p)).transpose()?,
    };
    if esp.is_none() && xbootldr.is_none() {
        return Err(log_error_synthetic!(
            Errno::ENOKEY,
            "Neither ESP nor XBOOTLDR found, refusing."
        ));
    }
    Ok(UnlinkContext {
        root,
        entry_token: args.entry_token.clone(),
        esp: esp.map(Into::into),
        xbootldr: xbootldr.map(Into::into),
    })
}

/// Without an ID this is about the oldest commit.
fn run_unlink(c: &mut UnlinkContext, id: Option<&str>, dry_run: bool) -> Result {
    let full = |p: &Option<UnlinkPlace>| {
        p.as_ref()
            .map(|p| path_join(&[c.root.path.as_deref().unwrap_or_default(), &p.path]))
    };
    let (x, y) = (full(&c.esp), full(&c.xbootldr));
    let devid = |p: &Option<UnlinkPlace>| p.as_ref().map_or(0, |p| p.devid);
    let config = boot_config_load_and_select(
        c.root.path.as_deref(),
        (x.as_deref(), devid(&c.esp)),
        (y.as_deref(), devid(&c.xbootldr)),
    )?;

    let ids = match id {
        Some(id) => vec![id.to_owned()],
        None => {
            let machine_id = match id128_get_machine_at(c.root.fd()) {
                Err(e) if errno_is_machine_id_unset(e) => Id128::NULL,
                r => r.map_err(|e| log_error_errno!(e, "Failed to get machine-id"))?,
            };
            let e = secure_getenv("KERNEL_INSTALL_CONF_ROOT");
            let rfd = if e.is_some() { XAT_FDROOT } else { c.root.fd() };
            boot_entry_token_ensure_at(rfd, e.as_deref(), machine_id, false, &mut c.entry_token)?;

            let token = c.entry_token.token.as_deref().unwrap_or_default();
            let mut ids = boot_config_find_oldest_commit(&config, token).map_err(|e| match e {
                Errno::ENXIO => {
                    log_error_errno_field!(e, "No suitable boot menu entry to delete found.")
                }
                Errno::EBUSY => {
                    log_error_errno_field!(
                        e,
                        "Refusing to remove currently booted boot menu entry."
                    )
                }
                e => log_error_errno!(e, "Failed to find suitable oldest boot menu entry"),
            })?;
            for id in &ids {
                log_info!("Will unlink '{id}'.");
            }
            ids.sort();
            ids.dedup();
            ids
        }
    };

    let mut r = Ok(());
    if let (Some(esp), Some(x)) = (&c.esp, &x) {
        gather(
            &mut r,
            unlink_entry(
                &config,
                x,
                esp.fd.as_fd(),
                BootEntrySource::Esp,
                &ids,
                dry_run,
            ),
        );
    }
    if let (Some(xbootldr), Some(y)) = (&c.xbootldr, &y)
        && xbootldr.devid != devid(&c.esp)
    {
        gather(
            &mut r,
            unlink_entry(
                &config,
                y,
                xbootldr.fd.as_fd(),
                BootEntrySource::Xbootldr,
                &ids,
                dry_run,
            ),
        );
    }
    r
}

pub fn verb_unlink(argv: &[String], _: usize, args: &mut Args) -> Result<i32> {
    let id = argv.get(1).filter(|id| !id.is_empty());
    if args.oldest != id.is_none() {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Exactly one of an entry ID or --oldest= must be specified."
        ));
    }
    let mut c = unlink_context_from_cmdline(args)?;
    run_unlink(&mut c, id.map(String::as_str), args.dry_run).map(|()| 0)
}

struct UnlinkParameters {
    root: RootParameter,
    esp_path: Option<String>,
    xbootldr_path: Option<String>,
    entry_token_type: Option<BootEntryTokenType>,
    id: Option<String>,
    oldest: bool,
}

static UNLINK_DISPATCH_TABLE: &[DispatchField<UnlinkParameters>] = sd_varlink::dispatch_table! {
    UnlinkParameters;
    "rootFileDescriptor", _,                    json::dispatch_uint32, root.fd_index,    0;
    "rootDirectory",      VariantType::String,  json::dispatch_path,   root.path,        0;
    "espPath",            VariantType::String,  json::dispatch_path,   esp_path,         0;
    "xbootldrPath",       VariantType::String,  json::dispatch_path,   xbootldr_path,    0;
    "bootEntryTokenType", VariantType::String,  crate::dispatch_boot_entry_token_type, entry_token_type, 0;
    "id",                 VariantType::String,  json::dispatch_string, id,               0;
    "oldest",             VariantType::Boolean, json::dispatch_bool,   oldest,           0;
};

pub fn vl_method_unlink(
    _: &mut Args,
    link: &Link<()>,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    let mut p = UnlinkParameters {
        root: RootParameter::default(),
        esp_path: None,
        xbootldr_path: None,
        entry_token_type: None,
        id: None,
        oldest: false,
    };
    link.dispatch(parameters, UNLINK_DISPATCH_TABLE, &mut p)?;
    if p.oldest == p.id.is_some()
        || p.id
            .as_deref()
            .is_some_and(|id| !efi_loader_entry_name_valid(id))
    {
        return link.error_invalid_parameter_name("id");
    }
    varlink_check_privileged_peer(link)?;

    let root = p.root.open(link)?;
    let found = |r: Result<BootPartition>| match r {
        Err(Errno::ENOKEY) => Ok(None),
        r => r.map(|p| Some(UnlinkPlace::from(p))),
    };
    let esp = found(find_esp_and_warn_at(
        root.fd(),
        p.esp_path.as_deref(),
        Some(false),
    ))?;
    let xbootldr = found(find_xbootldr_and_warn_at(
        root.fd(),
        p.xbootldr_path.as_deref(),
        Some(false),
    ))?;
    if esp.is_none() && xbootldr.is_none() {
        return link.error("io.systemd.BootControl.NoDollarBootFound", Value::NULL);
    }

    let entry_token = BootEntryToken {
        kind: p.entry_token_type.unwrap_or(BootEntryTokenType::Auto),
        token: None,
    };
    let mut c = UnlinkContext {
        root,
        entry_token,
        esp,
        xbootldr,
    };
    match run_unlink(&mut c, p.id.as_deref(), false) {
        Err(Errno::EUNATCH) => link.error(
            "io.systemd.BootControl.BootEntryTokenUnavailable",
            Value::NULL,
        ),
        Err(e) => Err(e),
        Ok(()) => link.reply(Value::NULL),
    }
}
