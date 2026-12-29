//! `SysInstallContext` of `src/sysinstall/sysinstall.c`: the installation itself. The work is done by systemd-repart,
//! systemd-creds and bootctl, which are started as Varlink services.

use std::borrow::Cow;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};

use nix::fcntl::OFlag;
use nix::mount::MntFlags;
use sd_basic::build_path::pin_callout_binary;
use sd_basic::chase::{ChaseFlags, chase_and_openat, chaseat};
use sd_basic::conf_files::{ConfFilesFlags, conf_files_list_strv};
use sd_basic::constants::conf_paths;
use sd_basic::efi_loader::efi_stub_get_device_part_uuid;
use sd_basic::efivars::{efi_get_variable_path, efi_loader_variable};
use sd_basic::env_file::parse_env_file;
use sd_basic::fd_util::XAT_FDROOT;
use sd_basic::fs_util::{XOpenFlags, xopenat_full};
use sd_basic::glyph_util::{Glyph, emoji_enabled, glyph};
use sd_basic::gpt::PartitionDesignator;
use sd_basic::image_policy::{ImagePolicy, PartitionPolicy, PartitionPolicyFlags};
use sd_basic::locale_setup::etc_vconsole_conf;
use sd_basic::log::{LOG_DEBUG, LOG_ERR};
use sd_basic::machine_credential::{
    MachineCredential, MachineCredentialContext, machine_credential_add, machine_credential_find,
};
use sd_basic::mount_util::umount_recursive;
use sd_basic::path_util::{path_extract_filename, path_find_last_component};
use sd_basic::stat_util::MODE_INVALID;
use sd_basic::string_table;
use sd_basic::time::{USEC_INFINITY, get_timezone_prefer_env};
use sd_basic::{
    Errno, Result, log_debug_errno, log_error_errno, log_info, log_notice, log_warning_errno,
};
use sd_boot_shared::find_esp::{BootPartition, find_esp_and_warn, find_xbootldr_and_warn};
use sd_dissect::dissect_image::{DissectImageFlags, mount_image_privately_interactively};
use sd_shared::{log_error_synthetic, log_full_synthetic};
use sd_varlink::json::{self, Builder, DispatchField, DispatchFlags, Value, VariantType};
use sd_varlink::varlink_util::varlink_call_and_log;
use sd_varlink::{Reply, Step, Varlink, dispatch_table, error_to_errno};

use crate::varlink::Link;

string_table! {
    pub enum ProgressPhase {
        EncryptCredentials = "encrypt-credentials",
        InstallPartitions = "install-partitions",
        MountPartitions = "mount-partitions",
        InstallKernel = "install-kernel",
        InstallBootloader = "install-bootloader",
        UnmountPartitions = "unmount-partitions",
    }
}

impl ProgressPhase {
    fn log_message(self) -> &'static str {
        match self {
            Self::EncryptCredentials => "Encrypting credentials...",
            Self::InstallPartitions => "Installing partitions...",
            Self::MountPartitions => "Mounting partitions...",
            Self::InstallKernel => "Installing kernel...",
            Self::InstallBootloader => "Installing boot loader...",
            Self::UnmountPartitions => "Unmounting partitions...",
        }
    }
}

#[derive(Default)]
pub struct SysInstallContext {
    pub copy_locale: bool,
    pub copy_keymap: bool,
    pub copy_timezone: bool,
    pub credentials: MachineCredentialContext,
    pub definitions: Vec<String>,
    pub erase: bool,
    pub node: String,
    /// The name and the file.
    pub kernel: Option<(String, OwnedFd)>,
    pub touch_variables: bool,
    /// The client that wants to know about progress.
    pub link: Option<Link>,
}

/// With an emoji in front, if the terminal can.
pub fn log_notice_with(g: Glyph, message: &str) {
    if emoji_enabled() {
        log_notice!("{} {message}", glyph(g));
    } else {
        log_notice!("{message}");
    }
}

/// Starts the program unless it runs already.
fn connect_to<'a>(link: &'a mut Option<Varlink>, name: &str) -> Result<&'a mut Varlink> {
    match link {
        Some(link) => Ok(link),
        None => {
            let (path, _fd) = pin_callout_binary(name)
                .map_err(|e| log_error_errno!(e, "Failed to find {name} binary"))?;
            let connected = Varlink::connect_exec::<&str>(&path, &[])
                .map_err(|e| log_error_errno!(e, "Failed to connect to {name}"))?;
            Ok(link.insert(connected))
        }
    }
}

pub fn connect_to_repart(link: &mut Option<Varlink>) -> Result<&mut Varlink> {
    if let Some(link) = link {
        // Another call may have changed it.
        link.set_relative_timeout(0);
    }
    connect_to(link, "systemd-repart")
}

fn repart_parameters(
    node: Option<&str>,
    erase: bool,
    dry_run: bool,
    definitions: &[String],
) -> Value {
    let mut b = Builder::new()
        .string("node", node)
        .string("empty", if erase { "force" } else { "allow" })
        .boolean("dryRun", dry_run);
    if !definitions.is_empty() {
        b = b.strv("definitions", definitions);
    }
    b.boolean("deferPartitionsEmpty", true)
        .boolean("deferPartitionsFactoryReset", true)
        .build()
}

/// What systemd-repart says about a disk, as far as it does.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RepartMetrics {
    pub min_size: Option<u64>,
    pub current_size: Option<u64>,
    pub need_free: Option<u64>,
    pub n_partitions: Option<u64>,
}

impl RepartMetrics {
    fn read(v: &Value) -> Self {
        const TABLE: &[DispatchField<RepartMetrics>] = dispatch_table! { RepartMetrics;
            "minimalSizeBytes", _, json::dispatch_optional(json::dispatch_uint64), min_size, 0;
            "currentSizeBytes", _, json::dispatch_optional(json::dispatch_uint64), current_size, 0;
            "needFreeBytes", _, json::dispatch_optional(json::dispatch_uint64), need_free, 0;
            "partitionCount", _, json::dispatch_optional(json::dispatch_uint64), n_partitions, 0;
        };
        let mut m = Self::default();
        match json::dispatch(v, TABLE, DispatchFlags::ALLOW_EXTENSIONS, &mut m) {
            Ok(_) => m,
            Err(_) => Self::default(),
        }
    }

    /// As a client gets them, along with an error or without.
    pub fn append_to(&self, b: Builder) -> Builder {
        b.non_null("currentSizeBytes", self.current_size)
            .non_null("needFreeBytes", self.need_free)
            .non_null("minimalSizeBytes", self.min_size)
    }
}

/// The errors of io.systemd.Repart.Run() that are about the disk: the name, the errno we use for it, and the message.
fn repart_disk_error(error_id: &str) -> Option<(&str, Errno, &'static str)> {
    let name = error_id.strip_prefix("io.systemd.Repart.")?;
    let (errno, message) = match name {
        "InsufficientFreeSpace" => (
            Errno::ENOSPC,
            "Not enough free space on disk, cannot install.",
        ),
        "DiskTooSmall" => (
            Errno::E2BIG,
            "Disk too small for installation, cannot install.",
        ),
        "ConflictingDiskLabelPresent" => (
            Errno::EHWPOISON,
            "A conflicting disk label is already present on the target disk, cannot install unless disk is erased.",
        ),
        _ => return None,
    };
    Some((name, errno, message))
}

/// Logs any other error of a method of systemd-repart, as an errno if it is one.
pub fn log_repart_error(method: &str, error_id: &str, parameters: &Value) -> Errno {
    match error_to_errno(error_id, parameters) {
        Errno::EBADR => log_error_synthetic!(
            Errno::EBADR,
            "Failed to issue io.systemd.Repart.{method}() varlink call: {error_id}"
        ),
        e => log_error_errno!(
            e,
            "Failed to issue io.systemd.Repart.{method}() varlink call"
        ),
    }
}

/// Asks systemd-repart whether the system fits. `ENOSPC`, `E2BIG` and `EHWPOISON`, about the disk, are logged at debug
/// level only, all other errors as such.
pub fn invoke_repart_dry_run(
    link: &mut Option<Varlink>,
    node: Option<&str>,
    erase: bool,
    definitions: &[String],
) -> (Result, RepartMetrics) {
    let mut metrics = RepartMetrics::default();
    let mut call = || {
        let reply = connect_to_repart(link)?
            .call_full(
                "io.systemd.Repart.Run",
                repart_parameters(node, erase, true, definitions),
            )
            .map_err(|e| {
                log_error_errno!(e, "Failed to issue io.systemd.Repart.Run() varlink call")
            })?;
        let Some(error_id) = &reply.error_id else {
            metrics = RepartMetrics::read(&reply.parameters);
            return Ok(());
        };
        let Some((_, errno, message)) = repart_disk_error(error_id) else {
            return Err(log_repart_error("Run", error_id, &reply.parameters));
        };
        if errno != Errno::EHWPOISON {
            metrics = RepartMetrics::read(&reply.parameters);
        }
        Err(log_full_synthetic!(LOG_DEBUG, errno, "{message}"))
    };
    let r = call();
    (r, metrics)
}

/// The stub knows which file on which partition it is, that is the ESP or XBOOTLDR of this system, not of the new one.
fn find_current_kernel() -> Result<(String, OwnedFd)> {
    let uuid = efi_stub_get_device_part_uuid().map_err(|e| match e {
        Errno::ENOENT => log_error_synthetic!(
            e,
            "Cannot find current kernel, no stub partition UUID passed via EFI variables."
        ),
        e => log_error_errno!(e, "Unable to determine stub partition UUID"),
    })?;
    let image = efi_get_variable_path(&efi_loader_variable("StubImageIdentifier")).map_err(
        |e| match e {
            Errno::ENOENT => log_error_synthetic!(
                e,
                "Cannot find current kernel, no stub EFI binary path passed."
            ),
            e => log_error_errno!(e, "Unable to determine stub EFI binary path"),
        },
    )?;

    // Every other error was logged.
    let check = |r: Result<BootPartition>| match r {
        Err(Errno::ENOKEY) => Ok(None),
        r => r.map(|p| Some(p).filter(|p| p.uuid == uuid)),
    };
    let partition = match check(find_esp_and_warn(None, None, Some(false)))? {
        Some(p) => Some(p),
        None => check(find_xbootldr_and_warn(None, None, Some(false)))?,
    };
    let Some(partition) = partition else {
        return Err(log_error_synthetic!(
            Errno::ENOENT,
            "Unable to find UKI on ESP/XBOOTLDR partitions."
        ));
    };

    let dir = partition.fd.as_fd();
    let flags = ChaseFlags::PROHIBIT_SYMLINKS | ChaseFlags::MUST_BE_REGULAR;
    let open_flags = OFlag::O_RDONLY | OFlag::O_CLOEXEC;
    let (resolved, fd) = chaseat(dir, dir, &image, flags)
        .and_then(|c| {
            Ok((
                c.path,
                chase_and_openat(dir, dir, &image, flags, open_flags)?,
            ))
        })
        .map_err(|e| {
            log_error_errno!(
                e,
                "Failed to find EFI binary '{image}' on partition '{}'",
                partition.path
            )
        })?;
    let name = path_extract_filename(&resolved)
        .map_err(|e| log_error_errno!(e, "Failed to extract UKI file name from '{resolved}'"))?;
    Ok((name, fd))
}

fn connect_to_bootctl(link: &mut Option<Varlink>) -> Result<&mut Varlink> {
    let link = connect_to(link, "bootctl")?;
    link.set_allow_fd_passing_output(true)
        .map_err(|e| log_error_errno!(e, "Failed to enable fd passing to bootctl"))?;
    Ok(link)
}

fn push_dup_fd(link: &mut Varlink, fd: BorrowedFd, what: &str) -> Result<u64> {
    link.push_dup_fd(fd)
        .map(|idx| idx as u64)
        .map_err(|e| log_error_errno!(e, "Failed to submit {what} fd onto Varlink connection"))
}

fn invoke_bootctl_install(
    link: &mut Option<Varlink>,
    variables: bool,
    root_dir: &str,
    root_fd: BorrowedFd,
) -> Result {
    let link = connect_to_bootctl(link)?;
    let fd_idx = push_dup_fd(link, root_fd, "root")?;
    varlink_call_and_log(
        link,
        "io.systemd.BootControl.Install",
        Builder::new()
            .string("operation", "new")
            .unsigned("rootFileDescriptor", fd_idx)
            .string("rootDirectory", root_dir)
            .boolean("touchVariables", variables),
    )
    .map(drop)
}

fn invoke_bootctl_link(
    link: &mut Option<Varlink>,
    root_dir: &str,
    root_fd: BorrowedFd,
    kernel_filename: &str,
    kernel_fd: BorrowedFd,
    encrypted_credentials: &[(String, String)],
) -> Result {
    let link = connect_to_bootctl(link)?;
    let extra_files: Vec<Value> = encrypted_credentials
        .iter()
        .map(|(name, blob)| {
            Builder::new()
                .string("filename", format!("{name}.cred").as_str())
                .base64("data", blob.as_bytes())
                .build()
        })
        .collect();
    let root_fd_idx = push_dup_fd(link, root_fd, "root")?;
    let kernel_fd_idx = push_dup_fd(link, kernel_fd, "kernel")?;
    varlink_call_and_log(
        link,
        "io.systemd.BootControl.Link",
        Builder::new()
            .unsigned("rootFileDescriptor", root_fd_idx)
            .string("rootDirectory", root_dir)
            .string_non_empty("kernelFilename", kernel_filename)
            .unsigned("kernelFileDescriptor", kernel_fd_idx)
            .non_empty("extraFiles", extra_files),
    )
    .map(drop)
}

/// The name of the locale for a category that is in effect.
fn current_locale(category: libc::c_int) -> Option<String> {
    // SAFETY: only asks, and nobody else changes the locale while the string is copied.
    let s = unsafe { libc::setlocale(category, std::ptr::null()) };
    if s.is_null() {
        return None;
    }
    // SAFETY: not null, so a string.
    let s = unsafe { std::ffi::CStr::from_ptr(s) };
    Some(s.to_string_lossy().into_owned())
}

fn add_credential(credentials: &mut MachineCredentialContext, id: &str, value: String) -> Result {
    machine_credential_add(credentials, id, value.into_bytes())
        .map_err(|_e| log_error_synthetic!(Errno::ENOMEM, "Out of memory."))
}

fn read_credential_locale(credentials: &mut MachineCredentialContext) -> Result {
    if machine_credential_find(credentials, "firstboot.locale").is_some()
        || machine_credential_find(credentials, "firstboot.locale-messages").is_some()
    {
        return Ok(());
    }
    // Without the variables LC_NUMERIC stands for the main locale: it is a very basic category, and not LC_MESSAGES,
    // for which there is a setting of its own.
    let l = std::env::var("LC_ALL")
        .or_else(|_| std::env::var("LANG"))
        .ok()
        .or_else(|| current_locale(libc::LC_NUMERIC));
    if let Some(l) = l.clone() {
        add_credential(credentials, "firstboot.locale", l)?;
    }
    if let Some(m) = current_locale(libc::LC_MESSAGES).filter(|m| Some(m) != l.as_ref()) {
        add_credential(credentials, "firstboot.locale-messages", m)?;
    }
    Ok(())
}

fn read_credential_keymap(credentials: &mut MachineCredentialContext) -> Result {
    if machine_credential_find(credentials, "firstboot.keymap").is_some() {
        return Ok(());
    }
    let path = etc_vconsole_conf();
    let [keymap] = match parse_env_file(path, ["KEYMAP"]) {
        Err(Errno::ENOENT) => return Ok(()),
        r => r.map_err(|e| log_error_errno!(e, "Failed to parse '{path}'"))?,
    };
    match keymap.filter(|k| !k.is_empty()) {
        Some(keymap) => add_credential(credentials, "firstboot.keymap", keymap),
        None => Ok(()),
    }
}

fn read_credential_timezone(credentials: &mut MachineCredentialContext) -> Result {
    if machine_credential_find(credentials, "firstboot.timezone").is_some() {
        return Ok(());
    }
    match get_timezone_prefer_env() {
        Ok(tz) => add_credential(credentials, "firstboot.timezone", tz),
        Err(e) => {
            log_warning_errno!(e, "Failed to read timezone, skipping timezone propagation");
            Ok(())
        }
    }
}

/// The name for the new system and the encrypted text.
fn encrypt_one_credential(
    link: &mut Option<Varlink>,
    input: &MachineCredential,
) -> Result<(String, String)> {
    struct EncryptReply {
        blob: Option<String>,
    }
    const TABLE: &[DispatchField<EncryptReply>] = dispatch_table! { EncryptReply;
        "blob", VariantType::String, json::dispatch_string, blob, 0;
    };
    log_info!("Encrypting credential '{}'...", input.id);
    let reply = varlink_call_and_log(
        connect_to(link, "systemd-creds")?,
        "io.systemd.Credentials.Encrypt",
        Builder::new()
            .string("name", input.id.as_str())
            .base64("data", &input.data)
            .string("scope", "system")
            // The TPM if there is one, but without is fine as well.
            .string("withKey", "auto_initrd"),
    )?;
    let mut p = EncryptReply { blob: None };
    json::dispatch(&reply, TABLE, DispatchFlags::ALLOW_EXTENSIONS, &mut p).map_err(|e| e.errno)?;
    Ok((input.id.clone(), p.blob.unwrap_or_default()))
}

/// The root and /usr/ are for /etc/machine-id and /etc/kernel/.
const fn image_policy() -> ImagePolicy {
    use PartitionPolicyFlags as F;
    const OS: F = F::VERITY
        .union(F::SIGNED)
        .union(F::UNPROTECTED)
        .union(F::ABSENT);
    const BOOT: F = F::UNPROTECTED.union(F::ABSENT);
    const POLICIES: &[PartitionPolicy] = &[
        PartitionPolicy {
            designator: PartitionDesignator::Root,
            flags: OS,
        },
        PartitionPolicy {
            designator: PartitionDesignator::Usr,
            flags: OS,
        },
        PartitionPolicy {
            designator: PartitionDesignator::Esp,
            flags: BOOT,
        },
        PartitionPolicy {
            designator: PartitionDesignator::Xbootldr,
            flags: BOOT,
        },
    ];
    ImagePolicy {
        default_flags: F::IGNORE,
        policies: Cow::Borrowed(POLICIES),
    }
}

/// Without definitions given those for installations if there are any, or none, so that systemd-repart takes its own.
pub fn settle_definitions(definitions: &[String]) -> Result<Vec<String>> {
    if !definitions.is_empty() {
        return Ok(definitions.to_vec());
    }
    let dirs = conf_paths("repart.sysinstall.d");
    let files = conf_files_list_strv(
        Some(".conf"),
        None,
        ConfFilesFlags::REGULAR
            | ConfFilesFlags::FILTER_MASKED
            | ConfFilesFlags::WARN
            | ConfFilesFlags::DONT_PREFIX_ROOT,
        &dirs,
    )
    .map_err(|e| log_error_errno!(e, "Failed to enumerate *.conf files"))?;
    Ok(if files.is_empty() { Vec::new() } else { dirs })
}

struct Progress {
    object: Option<String>,
    progress: Option<u64>,
}

impl SysInstallContext {
    fn notify(&self, phase: ProgressPhase, object: Option<&str>, percent: Option<u64>) {
        let g = if phase == ProgressPhase::EncryptCredentials {
            Glyph::LockAndKey
        } else {
            Glyph::ComputerDisk
        };
        log_notice_with(g, phase.log_message());

        let Some(link) = &self.link else {
            return;
        };
        let message = Builder::new()
            .enumeration("phase", phase.as_str())
            .string_non_empty("object", object)
            .non_null("progress", percent);
        if let Err(e) = link.notify(message) {
            log_debug_errno!(
                e,
                "Failed to send varlink notify progress notification, ignoring"
            );
        }
        if let Err(e) = link.flush() {
            log_debug_errno!(
                e,
                "Failed to flush varlink notify progress notification, ignoring"
            );
        }
    }

    pub fn read_credentials(&mut self) -> Result {
        if self.copy_locale {
            read_credential_locale(&mut self.credentials)?;
        }
        if self.copy_keymap {
            read_credential_keymap(&mut self.credentials)?;
        }
        if self.copy_timezone {
            read_credential_timezone(&mut self.credentials)?;
        }
        Ok(())
    }

    pub fn settle_kernel_image(&mut self, kernel_image: Option<&str>) -> Result {
        let Some(path) = kernel_image else {
            self.kernel = Some(find_current_kernel()?);
            return Ok(());
        };
        let failed =
            |e| log_error_errno!(e, "Failed to extract filename from kernel path '{path}'");
        let last = path_find_last_component(path, false, &mut None)
            .and_then(|last| last.ok_or(Errno::EADDRNOTAVAIL))
            .map_err(failed)?;
        if last.rest.len() > last.name.len() {
            return Err(log_error_synthetic!(
                Errno::EISDIR,
                "Kernel path '{path}' refers to directory, must be regular file, refusing."
            ));
        }
        let flags = OFlag::O_RDONLY | OFlag::O_CLOEXEC;
        let fd = xopenat_full(XAT_FDROOT, path, flags, XOpenFlags::REGULAR, MODE_INVALID)
            .map_err(|e| log_error_errno!(e, "Failed to open kernel image '{path}'"))?;
        self.kernel = Some((last.name.to_owned(), fd));
        Ok(())
    }

    /// Passes on progress and errors to our client.
    fn handle_repart_reply(&self, reply: &Reply) -> Result {
        const TABLE: &[DispatchField<Progress>] = dispatch_table! { Progress;
            "object", _, json::dispatch_string, object, 0;
            "progress", _, json::dispatch_optional(json::dispatch_uint64), progress, 0;
        };
        let mut p = Progress {
            object: None,
            progress: None,
        };
        json::dispatch(
            &reply.parameters,
            TABLE,
            DispatchFlags::ALLOW_EXTENSIONS,
            &mut p,
        )
        .map_err(|e| e.errno)?;

        if let Some(error_id) = &reply.error_id {
            if let Some((name, errno, message)) = repart_disk_error(error_id) {
                let e = log_full_synthetic!(LOG_ERR, errno, "{message}");
                if let Some(link) = &self.link {
                    let metrics = RepartMetrics::read(&reply.parameters);
                    link.error(
                        &format!("io.systemd.SysInstall.{name}"),
                        metrics.append_to(Builder::new()),
                    )?;
                    return Err(e);
                }
            }
            // As in C, that is said in addition if there is nobody to tell.
            return Err(log_repart_error("Run", error_id, &reply.parameters));
        }

        if (p.progress.is_some() || p.object.is_some()) && self.link.is_some() {
            self.notify(
                ProgressPhase::InstallPartitions,
                p.object.as_deref(),
                p.progress,
            );
        }
        Ok(())
    }

    fn invoke_repart_run(&self, repart_link: &mut Option<Varlink>) -> Result {
        let link = connect_to_repart(repart_link)?;
        // Copying the partitions may take long.
        link.set_relative_timeout(USEC_INFINITY);
        link.observe(
            "io.systemd.Repart.Run",
            repart_parameters(Some(&self.node), self.erase, false, &self.definitions),
        )
        .map_err(|e| log_error_errno!(e, "Failed to issue io.systemd.Repart.Run() varlink call"))?;

        // That of the last reply.
        let mut result = Ok(());
        while !link.is_idle() {
            let step = link
                .process()
                .map_err(|e| log_error_errno!(e, "Failed to process varlink connection"))?;
            match step {
                Step::Progress => {}
                Step::Reply(reply) => result = self.handle_repart_reply(&reply),
                Step::Idle => {
                    link.wait(USEC_INFINITY).map_err(|e| {
                        log_error_errno!(e, "Failed to wait for varlink connection events")
                    })?;
                }
            }
        }
        result
    }

    pub fn run(&self, repart_link: &mut Option<Varlink>) -> Result {
        use DissectImageFlags as F;
        self.notify(ProgressPhase::EncryptCredentials, None, None);
        let mut creds_link = None;
        let encrypted_credentials = self
            .credentials
            .credentials
            .iter()
            .map(|c| encrypt_one_credential(&mut creds_link, c))
            .collect::<Result<Vec<_>>>()?;

        self.notify(ProgressPhase::InstallPartitions, None, None);
        self.invoke_repart_run(repart_link)?;

        self.notify(ProgressPhase::MountPartitions, None, None);
        let (root_dir, root_fd, loop_device) = mount_image_privately_interactively(
            &self.node,
            Some(&image_policy()),
            F::REQUIRE_ROOT
                | F::RELAX_VAR_CHECK
                | F::ALLOW_USERSPACE_VERITY
                | F::DISCARD_ANY
                | F::GPT_ONLY
                | F::FSCK
                | F::USR_NO_ROOT
                | F::ADD_PARTITION_DEVICES
                | F::PIN_PARTITION_DEVICES,
        )
        .map_err(|e| log_error_errno!(e, "Failed to mount new image"))?;
        let mounted = Mounted(Some(root_dir));
        let root_dir = mounted.0.as_deref().unwrap_or_default();

        self.notify(ProgressPhase::InstallKernel, None, None);
        let mut bootctl_link = None;
        let (kernel_filename, kernel_fd) = self.kernel.as_ref().ok_or(Errno::EINVAL)?;
        invoke_bootctl_link(
            &mut bootctl_link,
            root_dir,
            root_fd.as_fd(),
            kernel_filename,
            kernel_fd.as_fd(),
            &encrypted_credentials,
        )?;

        self.notify(ProgressPhase::InstallBootloader, None, None);
        let variables = self.touch_variables;
        invoke_bootctl_install(&mut bootctl_link, variables, root_dir, root_fd.as_fd())?;

        self.notify(ProgressPhase::UnmountPartitions, None, None);
        drop(root_fd);
        if let Err(e) = mounted.umount() {
            log_warning_errno!(e, "Failed to unmount target disk, proceeding anyway");
        }
        drop(loop_device);
        nix::unistd::sync();
        Ok(())
    }
}

/// `umount_and_freep()`
struct Mounted(Option<String>);

impl Mounted {
    fn umount(mut self) -> Result {
        match self.0.take() {
            Some(path) => umount_recursive(&path, MntFlags::empty()).map(drop),
            None => Ok(()),
        }
    }
}

impl Drop for Mounted {
    fn drop(&mut self) {
        if let Some(path) = &self.0 {
            let _ = umount_recursive(path, MntFlags::empty());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metrics() {
        let v = Builder::new()
            .unsigned("minimalSizeBytes", 5u64)
            .unsigned("needFreeBytes", 7u64)
            .string("foo", "bar")
            .build();
        let m = RepartMetrics::read(&v);
        assert_eq!((m.min_size, m.current_size), (Some(5), None));
        assert_eq!((m.need_free, m.n_partitions), (Some(7), None));
        assert_eq!(
            m.append_to(Builder::new()).build().to_string(),
            r#"{"needFreeBytes":7,"minimalSizeBytes":5}"#
        );
        assert_eq!(RepartMetrics::read(&Value::NULL), RepartMetrics::default());
    }

    #[test]
    fn disk_errors() {
        let errno = |id| repart_disk_error(id).map(|(_, e, _)| e);
        assert_eq!(errno("io.systemd.Repart.DiskTooSmall"), Some(Errno::E2BIG));
        assert_eq!(errno("io.systemd.Repart.NoCandidateDevices"), None);
        assert_eq!(errno("DiskTooSmall"), None);
    }

    #[test]
    fn the_policy_is_valid() {
        let s = sd_basic::image_policy::image_policy_to_string(Some(&image_policy()), false);
        assert_eq!(
            s,
            "root=verity+signed+unprotected+absent:usr=verity+signed+unprotected+absent:esp=unprotected+absent:xbootldr=unprotected+absent:=unused+absent"
        );
    }
}
