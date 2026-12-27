//! Acquiring and installing versions, and removing others.

use std::rc::Rc;

use sd_basic::env_util::secure_getenv_bool;
use sd_basic::glyph_util::{Glyph, glyph};
use sd_basic::os_util::parse_os_release;
use sd_basic::sd_daemon::sd_notify;
use sd_basic::string_util::strverscmp_improved;
use sd_basic::time::USEC_PER_MINUTE;
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_error_errno, log_info, log_notice, log_warning,
};
use sd_shared::log_error_synthetic;
use sd_varlink::json::{Builder, Value};
use sd_varlink::varlink_util::varlink_execute_directory;

use crate::sysupdate_cleanup::{
    installdb_cleanup_component, installdb_list_components, ret_gather,
};
use crate::sysupdate_instance::Instance;
use crate::sysupdate_resource::{ResourceSide, resource_find_instance};
use crate::sysupdate_transfer::{
    TransferProgress, transfer_acquire_instance, transfer_compute_temporary_paths,
    transfer_install_instance, transfer_process_partial_and_pending_instance, transfer_vacuum,
};
use crate::sysupdate_update_set::UpdateSet;
use crate::sysupdate_update_set_flags::UpdateSetFlags as F;
use crate::sysupdate_util::reboot_now;

use super::cmdline::{Arguments, context_from_cmdline, dump_json, refuse_selection};
use super::context::{
    Context, ReadDefinitionsFlags, SelectMode, context_from_base_with_component,
    context_list_components, context_load_offline, context_load_online,
};
use super::update_sets::{context_discover_update_sets_by_flag, context_update_set_by_version};

const VARLINK_DIR_SYSUPDATE_NOTIFY_HOOK: &str = "/run/systemd/sysupdate/notify/";

fn notify(state: &str) {
    let _ = sd_notify(false, state);
}

fn context_vacuum(
    c: &mut Context,
    args: &Arguments,
    space: u64,
    extra_protected_version: Option<&str>,
) -> Result {
    let ellipsis = glyph(Glyph::Ellipsis);
    if space == 0 {
        log_info!("Making room{ellipsis}");
    } else {
        log_info!("Making room for {space} updates{ellipsis}");
    }

    let mut count = 0;
    let instances_max = c.instances_max;
    for t in &mut c.transfers {
        // No space is needed if nothing will be downloaded.
        if extra_protected_version.is_some_and(|v| resource_find_instance(&t.target, v).is_some()) {
            continue;
        }
        count = count.max(transfer_vacuum(
            t,
            instances_max,
            space,
            extra_protected_version,
        )?);
    }
    let mut disabled_count = 0u64;
    for t in &mut c.disabled_transfers {
        // All of its instances.
        if transfer_vacuum(t, instances_max, u64::MAX, None)? > 0 {
            disabled_count += 1;
        }
    }

    if args.json_format_flags.enabled() {
        return dump_json(
            args,
            &Builder::new()
                .integer("removed", count)
                .unsigned("disabledTransfers", disabled_count)
                .build(),
        );
    }
    if count > 0 && disabled_count > 0 {
        log_info!("Removed {count} instances, and {disabled_count} disabled transfers.");
    } else if count > 0 {
        log_info!("Removed {count} instances.");
    } else if disabled_count > 0 {
        log_info!("Removed {disabled_count} disabled transfers.");
    } else {
        log_info!("Found nothing to remove.");
    }
    Ok(())
}

/// The progress of one of `n` transfers, as part of the whole.
fn context_on_acquire_progress(i: usize, n: usize, version: String) -> TransferProgress {
    Box::new(move |percentage| {
        let done = usize::try_from(percentage).map_err(|_e| Errno::EINVAL)?;
        let base = 100 * 100 * i / n;
        let scaled = 100 * done / n;
        let overall = (base + scaled) / 100;
        log_debug!(
            "Transfer {}/{n} is {percentage}% complete ({overall}% overall).",
            i + 1
        );
        sd_notify(
            false,
            &format!(
                "X_SYSUPDATE_PROGRESS={overall}\n\
                 X_SYSUPDATE_TRANSFERS_LEFT={}\n\
                 X_SYSUPDATE_TRANSFERS_DONE={i}\n\
                 STATUS=Updating to '{version}' ({overall}% complete).",
                n - i
            ),
        )
        .map(drop)
    })
}

/// The version that was specified, or the candidate. `None` if there is nothing to do.
fn select_update_set(c: &Context, version: Option<&str>) -> Result<Option<usize>> {
    match version {
        Some(version) => match context_update_set_by_version(c, version) {
            None => Err(log_error_synthetic!(
                Errno::ENOENT,
                "Update '{version}' not found."
            )),
            us => Ok(us),
        },
        None => {
            if c.candidate.is_none() {
                log_info!("No update needed.");
            }
            Ok(c.candidate)
        }
    }
}

fn verify_update_set(c: &Context, us: &UpdateSet) -> Result {
    let version = &us.version;
    if us.flags.contains(F::OBSOLETE) {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Selected update '{version}' is obsolete, refusing."
        ));
    }
    if !us.flags.contains(F::NEWEST) {
        log_notice!("Selected update '{version}' is not the newest, proceeding anyway.");
    }
    if c.newest_installed
        .is_some_and(|n| strverscmp_improved(&c.update_sets[n].version, version).is_gt())
    {
        log_notice!(
            "Selected update '{version}' is older than newest installed version, proceeding anyway."
        );
    }
    log_info!("Selected update '{version}' for install.");
    Ok(())
}

/// One for each transfer, in the same order.
#[expect(
    clippy::panic,
    reason = "upstream has the same assertion, since versions with missing instances are refused before"
)]
fn all_instances(us: &UpdateSet) -> Vec<Rc<Instance>> {
    us.instances
        .iter()
        .map(|i| match i {
            Some(i) => Rc::clone(i),
            None => panic!("version '{}' lacks an instance", us.version),
        })
        .collect()
}

/// Downloads a version, or copies it. Returns whether there is something to install then.
fn context_acquire(c: &mut Context, args: &Arguments, version: Option<&str>) -> Result<bool> {
    let Some(n) = select_update_set(c, version)? else {
        return Ok(false);
    };
    let us = &c.update_sets[n];
    let flags = us.flags;
    if flags.contains(F::INCOMPLETE) {
        log_info!(
            "Selected update '{}' is already installed, but incomplete. Repairing.",
            us.version
        );
    } else if flags.contains(F::PARTIAL) {
        return Err(log_error_synthetic!(
            Errno::EUCLEAN,
            "Selected update '{}' is already acquired and partially installed. Vacuum it to try installing again.",
            us.version
        ));
    } else if flags.contains(F::PENDING) {
        log_info!(
            "Selected update '{}' is already acquired and pending installation.",
            us.version
        );
        return context_process_partial_and_pending(c, version);
    } else if flags.contains(F::INSTALLED) {
        log_info!(
            "Selected update '{}' is already installed. Skipping update.",
            us.version
        );
        return Ok(false);
    }
    if !flags.contains(F::AVAILABLE) {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Selected update '{}' is not available, refusing.",
            us.version
        ));
    }
    verify_update_set(c, us)?;

    let version = us.version.clone();
    let instances = all_instances(us);
    // Before anything is removed, in case that a name is not possible.
    let metadata = c
        .transfers
        .iter_mut()
        .zip(&instances)
        .map(|(t, i)| transfer_compute_temporary_paths(t, i))
        .collect::<Result<Vec<_>>>()?;

    notify(&format!(
        "READY=1\nX_SYSUPDATE_VERSION={version}\nSTATUS=Making room for '{version}'."
    ));
    // One free space for each transfer. An earlier download of this version may have succeeded, and is not to be
    // removed just to acquire it again.
    context_vacuum(c, args, 1, Some(&version))?;
    if c.sync {
        nix::unistd::sync();
    }
    notify(&format!("STATUS=Updating to '{version}'."));

    let n_transfers = c.transfers.len();
    for (k, ((t, i), f)) in c
        .transfers
        .iter_mut()
        .zip(&instances)
        .zip(&metadata)
        .enumerate()
    {
        // There already, although the version is not complete.
        if i.side == ResourceSide::Target {
            continue;
        }
        let progress = context_on_acquire_progress(k, n_transfers, version.clone());
        transfer_acquire_instance(t, i, f, c.sync, progress)?;
    }
    if c.sync {
        nix::unistd::sync();
    }
    Ok(true)
}

/// Prepares the installation of a version that was acquired before.
fn context_process_partial_and_pending(c: &mut Context, version: Option<&str>) -> Result<bool> {
    let Some(n) = select_update_set(c, version)? else {
        return Ok(false);
    };
    let us = &c.update_sets[n];
    let flags = us.flags;
    if flags.contains(F::INCOMPLETE) {
        log_info!(
            "Selected update '{}' is already installed, but incomplete. Repairing.",
            us.version
        );
    } else if flags & (F::PARTIAL | F::PENDING | F::INSTALLED) == F::INSTALLED {
        log_info!(
            "Selected update '{}' is already installed. Skipping update.",
            us.version
        );
        return Ok(false);
    }
    if flags.contains(F::PARTIAL) {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Selected update '{}' is only partially downloaded, refusing.",
            us.version
        ));
    }
    if !flags.contains(F::PENDING) {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Selected update '{}' is not pending installation, refusing.",
            us.version
        ));
    }
    verify_update_set(c, us)?;

    let instances = all_instances(us);
    for (t, i) in c.transfers.iter_mut().zip(&instances) {
        transfer_process_partial_and_pending_instance(t, i)?;
    }
    Ok(true)
}

fn is_in_place(i: &Instance) -> bool {
    i.side == ResourceSide::Target && !i.is_pending
}

/// Without an update set nothing was installed, and we notify only since `$SYSTEMD_SYSUPDATE_FORCE_NOTIFY` says so.
fn context_notify_subscribers(c: &Context, us: Option<&UpdateSet>) {
    let mut resources: Vec<Value> = Vec::new();
    if let Some(us) = us {
        for (t, i) in c.transfers.iter().zip(&us.instances) {
            if i.as_ref().is_some_and(|i| is_in_place(i)) {
                continue;
            }
            // Where it was installed to, not where it came from.
            let target_path = if t.target.resource_type.is_filesystem() {
                &t.final_path
            } else {
                &t.partition_info.device
            };
            let mut resource = Builder::new().string("transfer", t.id.as_str());
            if let Some(path) = target_path {
                resource = resource.string("path", path.as_str());
            }
            resources.push(resource.build());
        }
    }
    let mut params = Builder::new();
    if let Some(component) = &c.component {
        params = params.string("component", component.as_str());
    }
    if let Some(us) = us {
        params = params.string("version", us.version.as_str());
    }
    if !resources.is_empty() {
        params = params.pair("resources", resources);
    }

    let r = varlink_execute_directory(
        VARLINK_DIR_SYSUPDATE_NOTIFY_HOOK.trim_end_matches('/'),
        "io.systemd.SysUpdate.Notify.OnCompletedUpdate",
        &params.build(),
        false,
        5 * USEC_PER_MINUTE,
        |path, reply| {
            if let Some(error) = &reply.error_id {
                log_warning!("Notification subscriber '{path}' returned error, ignoring: {error}");
            }
            Ok(())
        },
    );
    match r {
        Err(e) => {
            log_debug_errno!(
                e,
                "Failed to dispatch sysupdate notification to {VARLINK_DIR_SYSUPDATE_NOTIFY_HOOK}, ignoring"
            );
        }
        Ok(0) => {}
        Ok(n) => log_debug!(
            "Dispatched sysupdate notification to {n} subscribers in {VARLINK_DIR_SYSUPDATE_NOTIFY_HOOK}."
        ),
    }
}

/// Returns the position of what was installed.
fn context_install(c: &mut Context, version: Option<&str>) -> Result<Option<usize>> {
    let Some(n) = select_update_set(c, version)? else {
        return Ok(None);
    };
    let us = &c.update_sets[n];
    let version = us.version.clone();
    let instances = all_instances(us);
    notify(&format!(
        "READY=1\nX_SYSUPDATE_VERSION={version}\nSTATUS=Installing '{version}'."
    ));

    let mut transfers = std::mem::take(&mut c.transfers);
    let r = transfers
        .iter_mut()
        .zip(&instances)
        .filter(|(_, i)| !is_in_place(i))
        .try_for_each(|(t, i)| transfer_install_instance(c, t, i));
    c.transfers = transfers;
    r?;

    log_info!(
        "{} Successfully installed update '{version}'.",
        glyph(Glyph::Sparkles)
    );
    if c.root.is_none() {
        context_notify_subscribers(c, Some(&c.update_sets[n]));
    }
    notify(&format!("STATUS=Installed '{version}'."));
    Ok(Some(n))
}

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    struct UpdateActionFlags: u32 {
        const ACQUIRE = 1 << 0;
        const INSTALL = 1 << 1;
    }
}

/// Returns the position of what was installed, if anything was.
fn acquire_and_install(
    c: &mut Context,
    args: &Arguments,
    version: Option<&str>,
    action_flags: UpdateActionFlags,
) -> Result<Option<usize>> {
    let ready = if action_flags.contains(UpdateActionFlags::ACQUIRE) {
        context_acquire(c, args, version)
    } else {
        context_process_partial_and_pending(c, version)
    }?;
    if !action_flags.contains(UpdateActionFlags::INSTALL) {
        return Ok(None);
    }
    let installed = if ready {
        context_install(c, version)?
    } else {
        None
    };

    // Subscribers can ask to be told also if there was nothing to do, for example to refresh a policy.
    if installed.is_none() {
        match secure_getenv_bool("SYSTEMD_SYSUPDATE_FORCE_NOTIFY") {
            Ok(true) => context_notify_subscribers(c, None),
            Ok(false) | Err(Errno::ENXIO) => {}
            Err(e) => {
                log_debug_errno!(
                    e,
                    "Failed to parse $SYSTEMD_SYSUPDATE_FORCE_NOTIFY, ignoring"
                );
            }
        }
    }
    Ok(installed)
}

fn reboot_if_newer(applied: &UpdateSet, booted_version: &str) -> Result {
    let order = strverscmp_improved(&applied.version, booted_version);
    if order.is_gt() {
        log_notice!("Newly installed version is newer than booted version, rebooting.");
        reboot_now()
    } else if order.is_eq() && applied.flags.contains(F::INCOMPLETE) {
        log_notice!("Currently booted version was incomplete and has been repaired, rebooting.");
        reboot_now()
    } else {
        log_info!(
            "Booted version is newer or identical to newly installed version, not rebooting."
        );
        Ok(())
    }
}

fn context_update(
    c: &mut Context,
    args: &Arguments,
    version: Option<&str>,
    booted_version: Option<&str>,
    action_flags: UpdateActionFlags,
) -> Result {
    let mut ret = Ok(());
    let loaded = context_load_online(
        c,
        false,
        ReadDefinitionsFlags::REQUIRES_ENABLED_TRANSFERS
            | ReadDefinitionsFlags::REQUIRES_ANY_TRANSFERS
            | ReadDefinitionsFlags::REQUIRES_ENABLED_COMPONENT,
    );
    let installed = match loaded {
        Ok(()) => acquire_and_install(c, args, version, action_flags)?,
        // Without definitions there may still be something to clean up.
        Err(Errno::ENOENT) => {
            ret = Err(Errno::ENOENT);
            None
        }
        Err(e) => return Err(e),
    };

    if c.cleanup == Some(true) {
        ret_gather(&mut ret, installdb_cleanup_component(c));
    }
    if let (Some(n), Some(booted_version)) = (installed, booted_version) {
        ret_gather(&mut ret, reboot_if_newer(&c.update_sets[n], booted_version));
    }
    ret
}

fn get_booted_version(root: Option<&str>, field: &str) -> Result<String> {
    let [booted_version] = parse_os_release(root, ["IMAGE_VERSION"])
        .map_err(|e| log_error_errno!(e, "Failed to parse /etc/os-release"))?;
    booted_version
        .ok_or_else(|| log_error_synthetic!(Errno::ENODATA, "/etc/os-release lacks {field} field."))
}

fn verb_update_impl(
    argv: &[String],
    args: &Arguments,
    action_flags: UpdateActionFlags,
) -> Result<i32> {
    let version = argv.get(1).map(String::as_str);
    let mut c = context_from_cmdline(args);
    refuse_selection(&c, &argv[0], true)?;
    if c.instances_max < 2 {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "The --instances-max= argument must be >= 2 while updating"
        ));
    }

    // This applies to the booted system, for which reason parse_argv() refuses to combine it with components.
    let booted_version = if c.reboot {
        Some(get_booted_version(c.root.as_deref(), "IMAGE_VERSION")?)
    } else {
        None
    };
    let booted_version = booted_version.as_deref();

    if c.component_select == SelectMode::Explicit {
        return context_update(&mut c, args, version, booted_version, action_flags).map(|()| 0);
    }

    // First the installation without components, if there is one. This mounts the image, so that the components are those
    // of the image and not those of the host.
    let mut ret = Ok(());
    let r = context_update(&mut c, args, version, booted_version, action_flags);
    if r != Err(Errno::ENOENT) {
        ret_gather(&mut ret, r);
    }
    let component_names = match context_list_components(&c) {
        Ok(names) => names,
        Err(e) => {
            ret_gather(&mut ret, Err(e));
            return ret.map(|()| 0);
        }
    };
    for name in component_names {
        let mut cc = context_from_base_with_component(&c, &name);
        let r = context_update(&mut cc, args, version, booted_version, action_flags);
        // It is disabled.
        if r != Err(Errno::EHOSTDOWN) {
            ret_gather(&mut ret, r);
        }
    }
    ret.map(|()| 0)
}

pub(super) fn verb_update(argv: &[String], _: usize, args: &mut Arguments) -> Result<i32> {
    let mut flags = UpdateActionFlags::INSTALL;
    if !args.offline {
        flags |= UpdateActionFlags::ACQUIRE;
    }
    verb_update_impl(argv, args, flags)
}

pub(super) fn verb_acquire(argv: &[String], _: usize, args: &mut Arguments) -> Result<i32> {
    verb_update_impl(argv, args, UpdateActionFlags::ACQUIRE)
}

pub(super) fn verb_vacuum(argv: &[String], _: usize, args: &mut Arguments) -> Result<i32> {
    let mut c = context_from_cmdline(args);
    refuse_selection(&c, &argv[0], false)?;
    if c.instances_max < 1 {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "The --instances-max= argument must be >= 1 while vacuuming"
        ));
    }
    context_load_offline(&mut c, false, ReadDefinitionsFlags::REQUIRES_ANY_TRANSFERS)?;
    context_vacuum(&mut c, args, 0, None).map(|()| 0)
}

pub(super) fn verb_cleanup(argv: &[String], _: usize, args: &mut Arguments) -> Result<i32> {
    let mut c = context_from_cmdline(args);
    if c.cleanup == Some(false) {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Invocation of 'cleanup' with --cleanup=no is contradictory, refusing."
        ));
    }
    refuse_selection(&c, &argv[0], true)?;
    context_load_offline(&mut c, false, ReadDefinitionsFlags::empty())?;

    let mut ret = Ok(());
    ret_gather(&mut ret, installdb_cleanup_component(&mut c));
    if c.component_select == SelectMode::All {
        let components = installdb_list_components(&c)
            .map_err(|e| log_error_errno!(e, "Failed to enumerate components"))?;
        for component in components {
            let mut cc = context_from_cmdline(args);
            cc.component = Some(component);
            context_load_offline(&mut cc, false, ReadDefinitionsFlags::empty())?;
            ret_gather(&mut ret, installdb_cleanup_component(&mut cc));
        }
    }
    ret.map(|()| 0)
}

pub(super) fn verb_pending_or_reboot(
    argv: &[String],
    _: usize,
    args: &mut Arguments,
) -> Result<i32> {
    let verb = argv[0].as_str();
    let mut c = context_from_cmdline(args);
    if c.image.is_some() || c.root.is_some() {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "The --root=/--image= switches may not be combined with the '{verb}' operation."
        ));
    }
    if c.feature_select != SelectMode::Explicit {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "--feature-all/--feature-suggested is not supported for '{verb}'."
        ));
    }
    if c.component.is_some() || c.component_select != SelectMode::Explicit {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "The --component=, --component-all and --component-suggested switches may not be combined with the '{verb}' operation, which only applies to the booted OS version."
        ));
    }
    context_load_offline(
        &mut c,
        false,
        ReadDefinitionsFlags::REQUIRES_ENABLED_TRANSFERS
            | ReadDefinitionsFlags::REQUIRES_ANY_TRANSFERS
            | ReadDefinitionsFlags::REQUIRES_ENABLED_COMPONENT,
    )?;

    log_info!(
        "Determining installed update sets{}",
        glyph(Glyph::Ellipsis)
    );
    context_discover_update_sets_by_flag(&mut c, F::INSTALLED);
    let Some(newest_installed) = c
        .newest_installed
        .map(|n| c.update_sets[n].version.as_str())
    else {
        return Err(log_error_synthetic!(
            Errno::ENODATA,
            "Couldn't find any suitable installed versions."
        ));
    };
    let booted_version = get_booted_version(None, "IMAGE_VERSION=")?;

    let order = strverscmp_improved(newest_installed, &booted_version);
    if order.is_gt() {
        log_notice!(
            "Newest installed version '{newest_installed}' is newer than booted version '{booted_version}'.{}",
            if verb == "pending" {
                " Reboot recommended."
            } else {
                ""
            }
        );
        if verb == "reboot" {
            reboot_now()?;
        }
        return Ok(0);
    }
    if order.is_eq() {
        log_info!(
            "Newest installed version '{newest_installed}' matches booted version '{booted_version}'."
        );
    } else {
        log_warning!(
            "Newest installed version '{newest_installed}' is older than booted version '{booted_version}'."
        );
    }
    // The exit status of 'pending' says that there is nothing newer.
    Ok(i32::from(verb == "pending"))
}
