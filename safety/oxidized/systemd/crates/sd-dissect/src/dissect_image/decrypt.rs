//! The part of dissect-image.c that sets up what is between partitions and file systems: dm-verity and LUKS.

use std::cell::Cell;
use std::os::fd::{AsFd, OwnedFd};
use std::rc::Rc;

use nix::fcntl::{OFlag, open};
use nix::sys::stat::{Mode, fstat};
use sd_basic::ask_password_api::{AskPasswordFlags, AskPasswordRequest, ask_password_auto};
use sd_basic::conf_files::{ConfFilesFlags, conf_files_list_strv};
use sd_basic::constants::conf_paths;
use sd_basic::env_util::secure_getenv_bool;
use sd_basic::errno::errno_is_device_absent;
use sd_basic::escape::xescape;
use sd_basic::fileio::read_full_file;
use sd_basic::gpt::{PartitionDesignator, partition_verity_hash_of};
use sd_basic::hexdecoct::{base64mem, hexmem};
use sd_basic::image_policy::{ImagePolicy, PartitionPolicyFlags, image_policy_get_exhaustively};
use sd_basic::path_util::{filename_is_valid, path_extract_filename};
use sd_basic::proc_cmdline::{ProcCmdlineFlags, proc_cmdline_get_bool};
use sd_basic::time::{
    USEC_INFINITY, USEC_PER_MSEC, Usec, format_timespan, now, parse_sec, usleep_safe,
};
use sd_basic::{Errno, Result};
use sd_device::{Device, DeviceMonitor};
use sd_shared::cryptsetup_util::{
    CRYPT_ACTIVATE_ALLOW_DISCARDS, CRYPT_ACTIVATE_READONLY, CRYPT_ANY_SLOT,
    CRYPT_DEACTIVATE_DEFERRED, CRYPT_VERITY, CryptDevice, crypt_deactivate_by_name,
};
use sd_varlink::json::Builder;
use sd_varlink::{Varlink, error_to_errno};

use super::{DissectImageFlags, DissectedImage, VeritySettings, probe_filesystem_full};
use crate::blockdev_util::btrfs_forget_device;
use crate::crypto_util::{pkcs7_extract_signers, pkcs7_verify_detached};
use crate::dm_util::{dm_deferred_remove_cancel, dm_node, dm_open};
use crate::loop_util::loop_device_relinquish;

const N_DEVICE_NODE_LIST_ATTEMPTS: u32 = 10;

struct DecryptedPartition {
    name: String,
    device: CryptDevice,
    relinquished: Cell<bool>,
}

/// The devices that were set up for an image. They go away with the last reference, unless they were
/// relinquished.
#[derive(Default)]
pub struct DecryptedImage {
    decrypted: Vec<DecryptedPartition>,
}

impl Drop for DecryptedImage {
    fn drop(&mut self) {
        // In reverse, since LUKS can be on top of verity.
        for p in self
            .decrypted
            .iter()
            .rev()
            .filter(|p| !p.relinquished.get())
        {
            let node = dm_node(&p.name);
            if let Err(e) = btrfs_forget_device(&node)
                && e != Errno::ENOENT
            {
                log_debug_errno!(e, "Failed to forget btrfs device {node}, ignoring");
            }
            // Lazily, since others may use the volume too by now.
            if let Err(e) = p
                .device
                .deactivate_by_name(&p.name, CRYPT_DEACTIVATE_DEFERRED)
            {
                log_debug_errno_field!(e, "Failed to deactivate encrypted partition {}", p.name);
            }
        }
    }
}

fn make_dm_name(base: &str, diskseq: u64, suffix: &str) -> Result<String> {
    let name = if diskseq != 0 {
        format!("{base}-{diskseq}{suffix}")
    } else {
        format!("{base}{suffix}")
    };
    if filename_is_valid(&name) {
        Ok(name)
    } else {
        Err(Errno::EINVAL)
    }
}

/// The active device, if it is for this root hash and has a signature or not as requested. `EINVAL` if not.
fn verity_can_reuse(verity: &VeritySettings, name: &str) -> Result<CryptDevice> {
    let cd = CryptDevice::init_by_name(name).map_err(|e| {
        log_debug_errno!(e, "Error opening verity device, crypt_init_by_name failed")
    })?;
    let signed = cd.verity_has_signature().map_err(|e| {
        log_debug_errno!(
            e,
            "Error opening verity device, crypt_get_verity_info failed"
        )
    })?;
    let (_, root_hash) = cd.volume_key_get(CRYPT_ANY_SLOT, &[]).map_err(|e| {
        log_debug_errno!(
            e,
            "Error opening verity device, crypt_volume_key_get failed"
        )
    })?;
    if root_hash[..] != verity.root_hash[..] {
        log_debug!("Error opening verity device, it already exists but root hashes are different.");
        return Err(Errno::EINVAL);
    }
    // Who asks for a signature must not get a device without, nor the other way around.
    if signed == verity.root_hash_sig.is_empty() {
        log_debug!(
            "Error opening verity device, it already exists but signature settings are not the same."
        );
        return Err(Errno::EINVAL);
    }
    Ok(cd)
}

/// Whether one of the certificates in /etc/verity.d/ and so on made the signature. Getting a certificate into the
/// keyrings that the kernel trusts is not possible everywhere.
fn validate_signature_userspace(
    verity: &VeritySettings,
    root: Option<&str>,
    flags: DissectImageFlags,
) -> Result<bool> {
    if !flags.contains(DissectImageFlags::ALLOW_USERSPACE_VERITY) {
        log_debug!("Userspace dm-verity signature authentication disabled via flag.");
        return Ok(false);
    }
    match secure_getenv_bool("SYSTEMD_ALLOW_USERSPACE_VERITY") {
        Ok(true) | Err(Errno::ENXIO) => {}
        Ok(false) => {
            log_debug!(
                "Userspace dm-verity signature authentication disabled via $SYSTEMD_ALLOW_USERSPACE_VERITY environment variable."
            );
            return Ok(false);
        }
        Err(e) => {
            log_debug_errno_field!(
                e,
                "Failed to parse $SYSTEMD_ALLOW_USERSPACE_VERITY environment variable, refusing userspace dm-verity signature authentication."
            );
            return Ok(false);
        }
    }
    match proc_cmdline_get_bool(
        "systemd.allow_userspace_verity",
        ProcCmdlineFlags::TRUE_WHEN_MISSING,
    ) {
        Ok(Some(false)) => {
            log_debug!(
                "Userspace dm-verity signature authentication disabled via systemd.allow_userspace_verity= kernel command line option."
            );
            return Ok(false);
        }
        Ok(_) => {}
        Err(e) => {
            log_debug_errno_field!(
                e,
                "Failed to parse systemd.allow_userspace_verity= kernel command line option, refusing userspace dm-verity signature authentication."
            );
            return Ok(false);
        }
    }

    let list_flags = ConfFilesFlags::REGULAR | ConfFilesFlags::FILTER_MASKED;
    let certs = conf_files_list_strv(Some(".crt"), root, list_flags, &conf_paths("verity.d"))
        .map_err(|e| log_debug_errno!(e, "Failed to enumerate certificates"))?;
    if certs.is_empty() {
        log_debug!("No userspace dm-verity certificates found.");
        return Ok(false);
    }
    let certs: Vec<(String, Vec<u8>)> = certs
        .into_iter()
        .filter_map(|path| match read_full_file(&path) {
            Ok(data) => Some((path, data)),
            Err(e) => {
                log_debug_errno!(e, "Failed to open '{path}', ignoring");
                None
            }
        })
        .collect();
    pkcs7_verify_detached(
        &verity.root_hash_sig,
        hexmem(&verity.root_hash).as_bytes(),
        &certs,
    )
}

/// `pcrextend_verity_word()`. The signers are part of it, so that it can be told which kind of extension it was if
/// each kind has a key of its own.
fn pcrextend_verity_word(
    name: &str,
    root_hash: &[u8],
    root_hash_sig: Option<&[u8]>,
) -> Result<String> {
    let signers = match root_hash_sig {
        Some(sig) if !sig.is_empty() => pkcs7_extract_signers(sig)?,
        _ => Vec::new(),
    };
    let signers: Vec<String> = signers
        .iter()
        .map(|(issuer, serial)| format!("{}/{}", hexmem(serial), base64mem(issuer)))
        .collect();
    Ok(format!(
        "verity:{}:{}:{}",
        xescape(name, ":"),
        hexmem(root_hash),
        signers.join(",")
    ))
}

/// `pcrextend_verity_now()`: measures what is used now, if there is a service for that.
pub fn pcrextend_verity_now(name: &str, root_hash: &[u8], root_hash_sig: Option<&[u8]>) -> Result {
    let word = pcrextend_verity_word(name, root_hash, root_hash_sig)?;
    let mut vl = Varlink::connect_address("/run/systemd/io.systemd.PCRExtend")?;
    let parameters = Builder::new()
        .string("nvpcr", "verity")
        .string("text", word.as_str())
        .string("eventType", "dm_verity");
    let reply = vl
        .call_full("io.systemd.PCRExtend.Extend", parameters)
        .map_err(|e| {
            log_debug_errno!(
                e,
                "Failed to issue io.systemd.PCRExtend.Extend() varlink call"
            )
        })?;
    if let Some(id) = &reply.error_id {
        let e = error_to_errno(id, &reply.parameters);
        if e == Errno::EBADR {
            log_debug_errno_field!(
                Errno::EBADR,
                "Failed to issue io.systemd.PCRExtend.Extend() varlink call: {id}"
            );
        } else {
            log_debug_errno!(
                e,
                "Failed to issue io.systemd.PCRExtend.Extend() varlink call"
            );
        }
        return Err(e);
    }
    log_debug!("Measurement of '{word}' into NvPCR 'verity' completed.");
    Ok(())
}

/// `do_crypt_activate_verity()`. Returns whether the kernel has checked a signature.
fn activate_verity(
    cd: &CryptDevice,
    root: Option<&str>,
    name: &str,
    verity: &VeritySettings,
    flags: DissectImageFlags,
    policy_flags: PartitionPolicyFlags,
) -> Result<bool> {
    let without_signature_allowed = policy_flags.contains(PartitionPolicyFlags::VERITY);
    let mut check_signature =
        !verity.root_hash_sig.is_empty() && policy_flags.contains(PartitionPolicyFlags::SIGNED);
    if check_signature {
        match secure_getenv_bool("SYSTEMD_DISSECT_VERITY_SIGNATURE") {
            Ok(b) => check_signature = b,
            Err(Errno::ENXIO) => {}
            Err(e) => {
                log_debug_errno_field!(e, "Failed to parse $SYSTEMD_DISSECT_VERITY_SIGNATURE");
            }
        }
    }
    let signature = check_signature.then_some(verity.root_hash_sig.as_slice());

    if let Some(signature) = signature {
        match cd.activate_by_signed_key(name, &verity.root_hash, signature, CRYPT_ACTIVATE_READONLY)
        {
            Ok(()) => {
                log_debug!("Verity activation via kernel signature logic worked.");
                let _ = pcrextend_verity_now(name, &verity.root_hash, Some(signature));
                return Ok(true);
            }
            Err(e) => {
                log_debug_errno!(
                    e,
                    "Validation of dm-verity signature failed via the kernel, trying userspace validation instead"
                );
                if validate_signature_userspace(verity, root, flags)? {
                    log_debug!(
                        "Verity activation via userspace signature logic worked, activating by root hash."
                    );
                } else {
                    log_debug!(
                        "Activation of signed Verity volume worked neither via the kernel nor in userspace, can't activate."
                    );
                    if !without_signature_allowed {
                        // The error of the kernel, which is about races too. But ENOKEY already means that a passphrase
                        // is missing.
                        return Err(if e == Errno::ENOKEY {
                            Errno::EDESTADDRREQ
                        } else {
                            e
                        });
                    }
                    log_debug!(
                        "Activation of signed Verity volume without validating signature is permitted by policy. Continuing."
                    );
                }
            }
        }
    } else if !without_signature_allowed {
        log_debug!("No-signature activation of Verity volume not allowed by policy, refusing.");
        return Err(Errno::ERFKILL);
    }

    cd.activate_by_volume_key(Some(name), &verity.root_hash, CRYPT_ACTIVATE_READONLY)
        .map_err(|e| log_debug_errno!(e, "Activation of Verity via root hash failed"))?;
    log_debug!("Activation of Verity via root hash succeeded.");
    let _ = pcrextend_verity_now(name, &verity.root_hash, signature);
    Ok(false)
}

fn verity_timeout() -> Usec {
    let default = 100 * USEC_PER_MSEC;
    // Slow machines may need more.
    let Ok(e) = std::env::var("SYSTEMD_DISSECT_VERITY_TIMEOUT_SEC") else {
        return default;
    };
    parse_sec(&e).unwrap_or_else(|e| {
        log_debug_errno_field!(
            e, "Failed to parse timeout specified in $SYSTEMD_DISSECT_VERITY_TIMEOUT_SEC, using the default timeout ({}).",
            format_timespan(default, USEC_PER_MSEC)
        );
        default
    })
}

/// `src/shared/udev-util.c`: waits until udev has made the symlink. `ETIMEDOUT` if it did not.
fn device_wait_for_devlink(devlink: &str, subsystem: &str, timeout: Usec) -> Result {
    let is_there = || match Device::new_from_devname(devlink) {
        Ok(d) => d.is_processed(),
        Err(e) if errno_is_device_absent(e) => Ok(false),
        Err(e) => Err(log_error_errno!(
            e,
            "Failed to create sd-device object from {devlink}"
        )),
    };
    if is_there()? {
        return Ok(());
    }
    let mut monitor =
        DeviceMonitor::new().map_err(|e| log_error_errno!(e, "Failed to acquire monitor"))?;
    monitor.filter_add_match_subsystem_devtype(subsystem, None);
    monitor
        .start()
        .map_err(|e| log_error_errno!(e, "Failed to start device monitor"))?;

    let deadline = now(libc::CLOCK_MONOTONIC).saturating_add(timeout);
    loop {
        // Also before the first wait: it may have happened just before the monitor was there.
        if is_there()? {
            return Ok(());
        }
        let left = deadline.saturating_sub(now(libc::CLOCK_MONOTONIC));
        if left == 0 {
            return Err(log_error_errno!(
                Errno::ETIMEDOUT,
                "Failed to wait for device to be initialized"
            ));
        }
        match sd_basic::io_util::fd_wait_for_event(monitor.fd(), libc::POLLIN, left) {
            Ok(0) | Err(Errno::EINTR) => {}
            Ok(_) => {
                // What it is does not matter, only that something happened.
                let _ = monitor.receive();
            }
            Err(e) => {
                return Err(log_error_errno!(
                    e,
                    "Failed to wait for device to be initialized"
                ));
            }
        }
    }
}

/// Turns the deferred removal of a device back on that is not going to be used after all.
struct RestoreDeferredRemove<'a>(Option<&'a str>);

impl Drop for RestoreDeferredRemove<'_> {
    fn drop(&mut self) {
        if let Some(name) = self.0 {
            let _ = crypt_deactivate_by_name(name, CRYPT_DEACTIVATE_DEFERRED);
        }
    }
}

enum Attempt {
    /// With the context of the device if somebody else has activated it.
    Opened(OwnedFd, Option<CryptDevice>),
    TryAgain,
    /// With this name it is not going to work.
    GiveUp,
}

struct VerityRequest<'a> {
    root: Option<&'a str>,
    verity: &'a VeritySettings,
    flags: DissectImageFlags,
    policy_flags: PartitionPolicyFlags,
}

fn open_node(node: &str) -> Result<OwnedFd> {
    open(
        node,
        OFlag::O_RDONLY | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC | OFlag::O_NOCTTY,
        Mode::empty(),
    )
}

/// Uses the device if there is one already, and activates it otherwise.
fn activate_or_reuse(cd: &CryptDevice, rq: &VerityRequest, name: &str) -> Result<Attempt> {
    let node = dm_node(name);
    let share = rq.flags.contains(DissectImageFlags::VERITY_SHARE);
    let fd = match open_node(&node) {
        Ok(fd) => Some(fd),
        Err(e) if errno_is_device_absent(e) => None,
        Err(e) => return Err(log_debug_errno!(e, "Failed to open verity device {node}")),
    };

    let (exists, signed_by_kernel) = if fd.is_some() {
        (true, false)
    } else {
        // libcryptsetup looks for the device after a failure: EEXIST if it is there now, ENODEV if somebody took it
        // away while it was set up, and EINVAL if it is in a state between.
        match activate_verity(cd, rq.root, name, rq.verity, rq.flags, rq.policy_flags) {
            Ok(by_kernel) => (false, by_kernel),
            Err(Errno::EINVAL) if share => return Ok(Attempt::GiveUp),
            Err(Errno::ENODEV) if share => return Ok(Attempt::TryAgain),
            Err(Errno::EEXIST | Errno::EBUSY) => (true, false),
            Err(e) => {
                return Err(log_debug_errno!(
                    e,
                    "Failed to activate verity device {node}"
                ));
            }
        }
    };

    // Upstream does the rest by name only, while others may remove the device and make it again at any time. Then it
    // mounts what a stale symlink leads to, or removes what somebody else is about to set up, for which it can wait
    // forever: there is no event for udev in that case. So hold it, until the caller does.
    let held = match dm_open(name) {
        Ok(held) => held,
        Err(e) if errno_is_device_absent(e) => return Ok(Attempt::TryAgain),
        Err(e) => return Err(log_debug_errno!(e, "Failed to open verity device {name}")),
    };

    let mut restore = RestoreDeferredRemove(None);
    if exists {
        // With EBUSY or ENXIO it is gone, see dm_cancel_deferred_remove() in the kernel.
        match dm_deferred_remove_cancel(name) {
            Ok(()) => {}
            Err(Errno::EBUSY | Errno::ENXIO) => return Ok(Attempt::TryAgain),
            Err(e) => {
                return Err(log_debug_errno!(
                    e,
                    "Failed to disable automated deferred removal for verity device {node}"
                ));
            }
        }
        restore.0 = Some(name);
    }

    let mut existing = None;
    // If our own was replaced before it was held, the other one may lack the signature.
    if exists || signed_by_kernel {
        match verity_can_reuse(rq.verity, name) {
            Ok(cd) => existing = Some(cd),
            Err(Errno::EINVAL) if share => return Ok(Attempt::GiveUp),
            Err(Errno::ENOENT | Errno::EBUSY | Errno::ENODEV) => return Ok(Attempt::TryAgain),
            Err(e) => {
                return Err(log_debug_errno!(
                    e,
                    "Failed to check if existing verity device {node} can be reused"
                ));
            }
        }
    }

    if exists && fd.is_none() {
        match device_wait_for_devlink(&node, "block", verity_timeout()) {
            Ok(()) => {}
            Err(Errno::ETIMEDOUT) if share => return Ok(Attempt::GiveUp),
            Err(e) => {
                return Err(log_debug_errno!(
                    e,
                    "Failed to wait device node symlink {node}"
                ));
            }
        }
    }

    let fd = match fd.map_or_else(|| open_node(&node), Ok) {
        Ok(fd) => fd,
        Err(e) if errno_is_device_absent(e) => return Ok(Attempt::TryAgain),
        Err(e) => return Err(log_debug_errno!(e, "Failed to open verity device {node}")),
    };
    if fstat(&fd)?.st_rdev != fstat(&held)?.st_rdev {
        log_debug!("{node} still leads to a device that is gone, trying again.");
        return Ok(Attempt::TryAgain);
    }
    // Deferred removal is turned on again once the image is mounted.
    restore.0 = None;
    Ok(Attempt::Opened(fd, existing))
}

/// Puts a verity device between the partition and its file system, if there is all that it takes.
fn verity_partition(
    m: &mut DissectedImage,
    designator: PartitionDesignator,
    verity_designator: PartitionDesignator,
    mut rq: VerityRequest,
    d: &mut DecryptedImage,
) -> Result {
    let verity = rq.verity;
    if verity.root_hash.is_empty()
        || verity.designator.unwrap_or(PartitionDesignator::Root) != designator
    {
        return Ok(());
    }
    let p = m.partition(designator);
    let (Some(data_node), true, true) = (p.node.clone(), p.found, p.fstype.is_some()) else {
        return Ok(());
    };
    let hash_node = match &verity.data_path {
        Some(path) => path.clone(),
        None => {
            let v = m.partition(verity_designator);
            match &v.node {
                Some(node) if v.found && v.fstype.as_deref() == Some("DM_verity_hash") => {
                    node.clone()
                }
                _ => return Ok(()),
            }
        }
    };
    if !rq
        .policy_flags
        .intersects(PartitionPolicyFlags::VERITY | PartitionPolicyFlags::SIGNED)
    {
        log_debug!("Attempted to unlock partition via Verity, but it's prohibited, skipping.");
        return Ok(());
    }

    let own_name = || {
        let diskseq = m.loop_device.as_ref().map_or(0, |l| l.diskseq);
        make_dm_name(&path_extract_filename(&data_node)?, diskseq, "-verity")
    };
    let mut name = if rq.flags.contains(DissectImageFlags::VERITY_SHARE) {
        // All who use the same volume come to the same name this way.
        make_dm_name(&hexmem(&verity.root_hash), 0, "-verity")?
    } else {
        own_name()?
    };

    let (fd, device) = loop {
        // A new one for another name: the library considers the data device in use otherwise.
        let cd = CryptDevice::init(&hash_node)?;
        cd.load(CRYPT_VERITY)?;
        cd.set_data_device(&data_node)?;

        let mut opened = None;
        for _ in 0..N_DEVICE_NODE_LIST_ATTEMPTS {
            match activate_or_reuse(&cd, &rq, &name)? {
                Attempt::Opened(fd, existing) => {
                    opened = Some((fd, existing));
                    break;
                }
                Attempt::GiveUp => break,
                Attempt::TryAgain => {
                    let _ = usleep_safe(2 * USEC_PER_MSEC);
                }
            }
        }
        if let Some((fd, existing)) = opened {
            break (fd, existing.unwrap_or(cd));
        }
        if !rq.flags.contains(DissectImageFlags::VERITY_SHARE) {
            log_debug!("All attempts to activate verity device {name} failed.");
            return Err(Errno::EBUSY);
        }
        // Then not together with others, but with a name of its own.
        rq.flags -= DissectImageFlags::VERITY_SHARE;
        name = own_name()?;
    };

    let p = m.partition_mut(designator);
    p.decrypted_node = Some(dm_node(&name));
    p.mount_node_fd = Some(fd);
    d.decrypted.push(DecryptedPartition {
        name,
        device,
        relinquished: Cell::new(false),
    });
    Ok(())
}

fn decrypt_partition(
    m: &mut DissectedImage,
    designator: PartitionDesignator,
    passphrase: Option<&str>,
    flags: DissectImageFlags,
    policy_flags: PartitionPolicyFlags,
    d: &mut DecryptedImage,
) -> Result {
    let diskseq = m.loop_device.as_ref().map_or(0, |l| l.diskseq);
    let p = m.partition_mut(designator);
    let (Some(node), Some("crypto_LUKS")) = (&p.node, p.fstype.as_deref()) else {
        return Ok(());
    };
    let passphrase = passphrase.ok_or(Errno::ENOKEY)?;
    if !policy_flags.contains(PartitionPolicyFlags::ENCRYPTED) {
        log_debug!("Attempted to unlock partition via LUKS, but it's prohibited.");
        return Err(Errno::ERFKILL);
    }

    // With verity as well LUKS goes on top of it, so that all we read is authenticated. That makes it read-only.
    let on_verity = p.decrypted_node.is_some();
    let source_node = p.decrypted_node.as_ref().unwrap_or(node);
    let name = make_dm_name(&path_extract_filename(node)?, diskseq, "-decrypted")?;

    let cd = CryptDevice::init(source_node)
        .map_err(|e| log_debug_errno!(e, "Failed to initialize dm-crypt"))?;
    cd.load(None)
        .map_err(|e| log_debug_errno!(e, "Failed to load LUKS metadata"))?;
    let mut activate_flags = 0;
    if flags.contains(DissectImageFlags::DEVICE_READ_ONLY) || on_verity {
        activate_flags |= CRYPT_ACTIVATE_READONLY;
    }
    if flags.contains(DissectImageFlags::DISCARD_ON_CRYPTO) && !on_verity {
        activate_flags |= CRYPT_ACTIVATE_ALLOW_DISCARDS;
    }
    cd.activate_by_passphrase(
        Some(&name),
        CRYPT_ANY_SLOT,
        passphrase.as_bytes(),
        activate_flags,
    )
    .map_err(|e| {
        log_debug_errno!(e, "Failed to activate LUKS device");
        if e == Errno::EPERM {
            Errno::EKEYREJECTED
        } else {
            e
        }
    })?;

    let node = dm_node(&name);
    let fd = open_node(&node).map_err(|e| log_debug_errno!(e, "Failed to open {node}"))?;
    d.decrypted.push(DecryptedPartition {
        name,
        device: cd,
        relinquished: Cell::new(false),
    });
    p.decrypted_node = Some(node);
    p.mount_node_fd = Some(fd);
    Ok(())
}

/// Sets up verity and LUKS where needed, and returns whether there was anything to do. `root` is where the
/// certificates for signatures are looked for.
///
/// The errors with a meaning of their own:
/// - `ENOKEY`: a partition is encrypted, and there is no passphrase
/// - `EKEYREJECTED`: the passphrase is wrong
/// - `EDESTADDRREQ`: the signature is by nobody who is trusted
/// - `EBUSY`: verity did not work, the kernel does not say why
/// - `ERFKILL`: the policy does not allow it
/// - `EEXIST`: there is a device of that name
pub fn dissected_image_decrypt(
    m: &mut DissectedImage,
    root: Option<&str>,
    passphrase: Option<&str>,
    verity: Option<&VeritySettings>,
    image_policy: Option<&ImagePolicy>,
    mut flags: DissectImageFlags,
) -> Result<bool> {
    if verity.is_some_and(|v| (1..16).contains(&v.root_hash.len())) {
        return Err(Errno::EINVAL);
    }
    if !m.encrypted && !m.verity_ready {
        return Ok(false);
    }
    if let Ok(share) = secure_getenv_bool("SYSTEMD_VERITY_SHARING") {
        flags.set(DissectImageFlags::VERITY_SHARE, share);
    }

    let mut d = DecryptedImage::default();
    let mut run = || -> Result {
        for i in PartitionDesignator::ALL
            .iter()
            .copied()
            .filter(|i| m.partition(*i).found)
            .collect::<Vec<_>>()
        {
            let policy_flags = image_policy_get_exhaustively(image_policy, i);
            if let (Some(k), Some(verity)) = (partition_verity_hash_of(i), verity) {
                verity_partition(
                    m,
                    i,
                    k,
                    VerityRequest {
                        root,
                        verity,
                        flags,
                        policy_flags,
                    },
                    &mut d,
                )?;
            }
            decrypt_partition(m, i, passphrase, flags, policy_flags, &mut d)?;
            let p = m.partition_mut(i);
            if p.decrypted_fstype.is_none()
                && let (Some(fd), Some(node)) = (&p.mount_node_fd, &p.decrypted_node)
            {
                match probe_filesystem_full(Some(fd.as_fd()), Some(node), 0, u64::MAX, true) {
                    Ok(t) => p.decrypted_fstype = t,
                    Err(Errno::EUCLEAN) => {}
                    Err(e) => return Err(e),
                }
            }
        }
        Ok(())
    };
    if let Err(e) = run() {
        for p in m
            .partitions
            .iter_mut()
            .filter(|p| p.decrypted_node.is_some())
        {
            p.decrypted_node = None;
            p.decrypted_fstype = None;
            p.mount_node_fd = None;
        }
        return Err(e);
    }
    m.decrypted_image = Some(Rc::new(d));
    Ok(true)
}

/// Asks for the passphrase if there is none, or if it is wrong.
pub fn dissected_image_decrypt_interactively(
    m: &mut DissectedImage,
    passphrase: Option<&str>,
    verity: Option<&VeritySettings>,
    image_policy: Option<&ImagePolicy>,
    flags: DissectImageFlags,
) -> Result<bool> {
    const REQUEST: AskPasswordRequest = AskPasswordRequest {
        message: Some("Please enter image passphrase:"),
        keyring: Some("dissect"),
        icon: None,
        id: Some("dissect"),
        credential: Some("dissect.passphrase"),
        flag_file: None,
        tty_fd: None,
        hup_fd: None,
        until: USEC_INFINITY,
    };
    let mut tries = if passphrase.is_some() { 2 } else { 3 };
    let mut answers;
    let mut passphrase = passphrase;
    loop {
        match dissected_image_decrypt(m, None, passphrase, verity, image_policy, flags) {
            Ok(r) => return Ok(r),
            Err(Errno::EKEYREJECTED) => {
                log_error_errno_field!(Errno::EKEYREJECTED, "Incorrect passphrase, try again!");
            }
            Err(Errno::EDESTADDRREQ) => {
                log_error_errno_field!(Errno::EDESTADDRREQ, "Image lacks recognized signature.");
                return Err(Errno::EDESTADDRREQ);
            }
            Err(Errno::ERFKILL) => {
                log_error_errno_field!(
                    Errno::ERFKILL,
                    "Unlocking of Verity/LUKS volumes not permitted by policy."
                );
                return Err(Errno::ERFKILL);
            }
            Err(Errno::ENOKEY) => {}
            Err(e) => return Err(log_error_errno!(e, "Failed to decrypt/set up image")),
        }
        if tries == 0 {
            log_error!("Too many retries.");
            return Err(Errno::EKEYREJECTED);
        }
        tries -= 1;
        answers = ask_password_auto(&REQUEST, AskPasswordFlags::empty())
            .map_err(|e| log_error_errno!(e, "Failed to query for passphrase"))?;
        passphrase = answers.first().map(String::as_str);
    }
}

/// From now on the devices stay until nobody uses them anymore.
pub fn dissected_image_relinquish(m: &mut DissectedImage) -> Result {
    if let Some(d) = &m.decrypted_image {
        for p in d.decrypted.iter().filter(|p| !p.relinquished.get()) {
            crypt_deactivate_by_name(&p.name, CRYPT_DEACTIVATE_DEFERRED)
                .map_err(|e| log_debug_errno!(e, "Failed to mark {} for auto-removal", p.name))?;
            p.relinquished.set(true);
        }
    }
    if let Some(l) = &m.loop_device {
        loop_device_relinquish(l);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_of_devices() {
        assert_eq!(
            make_dm_name("loop0p1", 0, "-verity").unwrap(),
            "loop0p1-verity"
        );
        assert_eq!(
            make_dm_name("loop0p1", 7, "-verity").unwrap(),
            "loop0p1-7-verity"
        );
        assert_eq!(make_dm_name("a/b", 7, "-verity"), Err(Errno::EINVAL));
    }

    #[test]
    fn measured_words() {
        assert_eq!(
            pcrextend_verity_word("a:b", &[0xab, 0xcd], None).unwrap(),
            "verity:a\\x3ab:abcd:"
        );
    }
}
