//! `src/bootctl/bootctl-install.c`

use std::cmp::Ordering;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};

use nix::dir::Dir;
use nix::fcntl::{AtFlags, OFlag};
use nix::sys::stat::{Mode, fchmod};
use nix::unistd::{AccessFlags, UnlinkatFlags, faccessat, unlinkat};
use sd_basic::ask_password_api::AskPasswordRequest;
use sd_basic::blockdev_util::{block_get_whole_disk, get_block_device_fd};
use sd_basic::chase::{
    ChaseFlags, chase, chase_and_accessat, chase_and_openat, chase_and_openat_full,
    chase_and_opendirat_full, chase_and_unlinkat, chaseat,
};
use sd_basic::config::BOOTLIBDIR;
use sd_basic::copy::{CopyFlags, copy_bytes, copy_times};
use sd_basic::dirent_util::read_entries;
use sd_basic::efi_api::{
    EfiPartition, efi_add_boot_option, efi_get_boot_option, efi_get_boot_options,
    efi_get_boot_order, efi_remove_boot_option, efi_set_boot_order,
};
use sd_basic::efivars::{
    EFI_VARIABLE_BOOTSERVICE_ACCESS, EFI_VARIABLE_NON_VOLATILE, EFI_VARIABLE_RUNTIME_ACCESS,
    EFI_VARIABLE_TIME_BASED_AUTHENTICATED_WRITE_ACCESS, efi_get_variable_string,
    efi_loader_variable, efi_set_variable, is_efi_boot,
};
use sd_basic::env_file::parse_env_file_fd;
use sd_basic::env_util::secure_getenv;
use sd_basic::fd_util::{XAT_FDROOT, fd_reopen};
use sd_basic::fileio::{WriteStringFileFlags, write_string_file_at};
use sd_basic::fs_util::{XOpenFlags, xopenat_full};
use sd_basic::glyph_util::{Glyph, glyph};
use sd_basic::id128::{
    Id128, errno_is_machine_id_unset, id128_get_machine_at, sd_id128_from_string,
};
use sd_basic::io_util::loop_write;
use sd_basic::log::{LOG_DEBUG, LOG_ERR, LOG_INFO, LOG_NOTICE};
use sd_basic::parse_util::safe_atou64;
use sd_basic::path_util::{empty_or_root, path_join, skip_leading_slash};
use sd_basic::rm_rf::{RemoveFlags, rm_rf_at};
use sd_basic::stat_util::{dir_is_empty_at, fd_is_temporary_fs};
use sd_basic::string_util::{endswith_no_case, strverscmp_improved};
use sd_basic::time::{USEC_INFINITY, USEC_PER_SEC, localtime_or_gmtime_usec, now};
use sd_basic::tmpfile_util::{LinkTmpfileFlags, link_tmpfile_at, open_tmpfile_linkable_at};
use sd_basic::umask_util::UmaskGuard;
use sd_basic::utf8::utf8_to_utf16;
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_debug_errno_field, log_error_errno, log_full,
    log_full_errno, log_full_errno_field, log_info, log_notice, log_warning, log_warning_errno,
    string_table,
};
use sd_boot_shared::boot_entry::{BootEntryToken, BootEntryTokenType, boot_entry_token_ensure_at};
use sd_boot_shared::find_esp::{BootPartition, find_esp_and_warn_at, find_xbootldr_and_warn_at};
use sd_boot_shared::kernel_config::load_kernel_install_conf_at;
use sd_boot_shared::pe_binary::pe_is_native_fd;
use sd_device::Device;
use sd_shared::crypto_util::{
    CertificateSourceType, KeySourceType, PrivateKey, X509, openssl_load_private_key_with_request,
    openssl_load_x509_certificate, pkcs7_sign_detached, x509_to_der,
};
use sd_shared::log_error_synthetic;
use sd_shared::parse_argument::parse_path_argument;
use sd_varlink::json::{self, DispatchField, DispatchFlags, Value, VariantType};
use sd_varlink::varlink_util::varlink_check_privileged_peer;
use sd_varlink::{Link, MethodFlags};

use crate::bootctl_random_seed::install_random_seed;
use crate::bootctl_util::{gather, get_efi_arch, get_file_version, sync_everything};
use crate::root::{Root, RootParameter};
use crate::{
    Args, GracefulMode, InstallSource, acquire_esp, acquire_xbootldr, arg_graceful,
    dispatch_boot_entry_token_type,
};

/// Longer ones confuse some firmware.
pub const EFI_BOOT_OPTION_DESCRIPTION_MAX: usize = 255;

string_table! {
    enum InstallOperation {
        New = "new",
        Update = "update",
        Remove = "remove",
        Test = "test",
    }
}

struct InstallContext {
    operation: InstallOperation,
    /// If there is no ESP, or the firmware is stubborn, that is not an error.
    graceful: bool,
    root: Root,
    machine_id: Id128,
    install_layout: Option<String>,
    entry_token: BootEntryToken,
    /// `None` to decide by the kind of token
    make_entry_directory: Option<bool>,
    install_source: InstallSource,
    /// With the path below the root, as below
    esp: BootPartition,
    xbootldr: Option<BootPartition>,
    secure_boot: Option<(X509, PrivateKey)>,
    touch_variables: Option<bool>,
}

impl InstallContext {
    /// `None` if there is no ESP and that is fine.
    fn from_cmdline(args: &mut Args, operation: InstallOperation) -> Result<Option<Self>> {
        let graceful = match arg_graceful(args) {
            GracefulMode::Force => true,
            GracefulMode::Yes => operation == InstallOperation::Update,
            GracefulMode::No => false,
        };
        let root = Root::from_cmdline(args)?;
        let esp = match acquire_esp(args, Some(false), graceful) {
            Err(Errno::ENOKEY) if graceful => None,
            r => Some(root.strip("ESP", r?)?),
        };
        let xbootldr = acquire_xbootldr(args, Some(false))?
            .map(|p| root.strip("XBOOTLDR", p))
            .transpose()?;
        let Some(esp) = esp else { return Ok(None) };
        Ok(Some(Self {
            operation,
            graceful,
            root,
            machine_id: Id128::NULL,
            install_layout: None,
            entry_token: args.entry_token.clone(),
            make_entry_directory: args.make_entry_directory,
            install_source: args.install_source,
            esp,
            xbootldr,
            secure_boot: None,
            touch_variables: args.touch_variables,
        }))
    }

    fn esp_fd(&self) -> BorrowedFd<'_> {
        self.esp.fd.as_fd()
    }

    /// The path of the ESP with the root.
    fn esp_full(&self) -> String {
        path_join(&[self.root.prefix(), &self.esp.path])
    }

    /// `$BOOT`: XBOOTLDR if there is one, else the ESP.
    fn dollar_boot(&self) -> &BootPartition {
        self.xbootldr.as_ref().unwrap_or(&self.esp)
    }

    fn dollar_boot_full(&self) -> String {
        path_join(&[self.root.prefix(), &self.dollar_boot().path])
    }

    fn token(&self) -> &str {
        self.entry_token.token.as_deref().unwrap_or_default()
    }
}

fn should_touch_install_variables(c: &InstallContext) -> bool {
    c.touch_variables
        .unwrap_or_else(|| is_efi_boot() && empty_or_root(c.root.path.as_deref()))
}

/// The machine ID that is to be used for boot entries, for old setups: this comes from kernel-install(8).
fn load_etc_machine_id(c: &mut InstallContext) -> Result {
    match id128_get_machine_at(c.root.fd()) {
        Err(e) if errno_is_machine_id_unset(e) => return Ok(()),
        r => c.machine_id = r.map_err(|e| log_error_errno!(e, "Failed to get machine-id"))?,
    }
    log_debug!(
        "Loaded machine ID {} from '{}/etc/machine-id'.",
        c.machine_id,
        c.root.prefix()
    );
    Ok(())
}

/// Settings from before there was a directory for them.
fn load_etc_machine_info(args: &Args, c: &mut InstallContext) -> Result {
    const MACHINE_INFO: &str = "/etc/machine-info";
    let root = c.root.prefix().to_owned();
    let j = path_join(&[&root, MACHINE_INFO]);
    let flags = OFlag::O_RDONLY | OFlag::O_CLOEXEC;
    let fd = match chase_and_openat(
        c.root.fd(),
        c.root.fd(),
        MACHINE_INFO,
        ChaseFlags::MUST_BE_REGULAR,
        flags,
    ) {
        Err(Errno::ENOENT) => return Ok(()),
        r => r.map_err(|e| log_error_errno!(e, "Failed to open '{j}'"))?,
    };
    let [layout, s] = parse_env_file_fd(
        fd.as_fd(),
        MACHINE_INFO,
        ["KERNEL_INSTALL_LAYOUT", "KERNEL_INSTALL_MACHINE_ID"],
    )
    .map_err(|e| log_error_errno!(e, "Failed to parse '{j}'"))?;

    if let Some(s) = s.filter(|s| !s.is_empty()) {
        if !args.quiet {
            log_notice!(
                "Read $KERNEL_INSTALL_MACHINE_ID from '{j}'. Please move it to \
                 '{root}/etc/kernel/entry-token'."
            );
        }
        c.machine_id = sd_id128_from_string(&s).map_err(|e| {
            log_error_errno!(
                e,
                "Failed to parse KERNEL_INSTALL_MACHINE_ID=\"{s}\" in '{j}'"
            )
        })?;
        log_debug!(
            "Loaded KERNEL_INSTALL_MACHINE_ID=\"{}\" from '{j}'.",
            c.machine_id
        );
    }
    if let Some(layout) = layout.filter(|l| !l.is_empty()) {
        if !args.quiet {
            log_notice!(
                "Read $KERNEL_INSTALL_LAYOUT from '{j}'. Please move it to the layout= setting of \
                 '{root}/etc/kernel/install.conf'."
            );
        }
        log_debug!("KERNEL_INSTALL_LAYOUT=\"{layout}\" is specified in '{j}'.");
        c.install_layout = Some(layout);
    }
    Ok(())
}

fn load_kernel_install_layout(c: &mut InstallContext) -> Result {
    let e = secure_getenv("KERNEL_INSTALL_CONF_ROOT");
    let conf = match &e {
        Some(e) => load_kernel_install_conf_at(None, Some(XAT_FDROOT), Some(e))?,
        None => load_kernel_install_conf_at(c.root.path.as_deref(), Some(c.root.fd()), None)?,
    };
    if let Some(layout) = conf.and_then(|conf| conf.layout).filter(|l| !l.is_empty()) {
        log_debug!("layout=\"{layout}\" is specified in config.");
        c.install_layout = Some(layout);
    }
    Ok(())
}

fn settle_make_entry_directory(args: &Args, c: &mut InstallContext) -> Result {
    load_etc_machine_id(c)?;
    load_etc_machine_info(args, c)?;
    load_kernel_install_layout(c)?;

    let e = secure_getenv("KERNEL_INSTALL_CONF_ROOT");
    let rfd = if e.is_some() { XAT_FDROOT } else { c.root.fd() };
    boot_entry_token_ensure_at(rfd, e.as_deref(), c.machine_id, false, &mut c.entry_token)?;
    log_debug!("Using entry token: {}", c.token());

    // Others than "bls" do not use the directory.
    let layout_type1 = c.install_layout.as_deref().is_none_or(|l| l == "bls");
    if c.make_entry_directory.is_none() {
        c.make_entry_directory = Some(
            layout_type1
                && (c.entry_token.kind != BootEntryTokenType::MachineId
                    || !machine_id_is_transient(c)?),
        );
    }
    if c.make_entry_directory == Some(true) && !layout_type1 {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "KERNEL_INSTALL_LAYOUT=\"{}\" is configured, but Boot Loader Specification Type #1 entry directory \
             creation was requested.",
            c.install_layout.as_deref().unwrap_or_default()
        ));
    }
    Ok(())
}

/// Whether the next boot will have another machine ID.
fn machine_id_is_transient(c: &InstallContext) -> Result<bool> {
    const MACHINE_ID: &str = "/etc/machine-id";
    let j = path_join(&[c.root.prefix(), MACHINE_ID]);
    let fd = chaseat(
        c.root.fd(),
        c.root.fd(),
        MACHINE_ID,
        ChaseFlags::MUST_BE_REGULAR,
    )
    .and_then(|chased| chased.fd.ok_or(Errno::EBADF))
    .map_err(|e| log_debug_errno!(e, "Unable to open '{j}'"))?;
    fd_is_temporary_fs(fd.as_fd()).map_err(|e| {
        log_debug_errno!(
            e,
            "Couldn't determine whether '{j}' is on a temporary file system"
        )
    })
}

/// Product and version are separated by a space.
fn split_version(s: &str) -> (&str, &str) {
    let (product, version) = s.split_at(s.find(' ').unwrap_or(s.len()));
    (product, version.trim_start_matches(' '))
}

fn compare_version(a: &str, b: &str) -> Ordering {
    strverscmp_improved(split_version(a).1, split_version(b).1)
}

fn same_product(a: &str, b: &str) -> bool {
    split_version(a).0 == split_version(b).0
}

/// `ESRCH` if one of the files is not from us, `ESTALE` if the other one is not older.
fn version_check(fd_from: BorrowedFd<'_>, from: &str, fd_to: BorrowedFd<'_>, to: &str) -> Result {
    let a = get_file_version(fd_from).map_err(|e| match e {
        Errno::ESRCH => {
            log_full_errno_field!(
                LOG_NOTICE,
                e,
                "Source file \"{from}\" does not carry version information!"
            )
        }
        e => log_error_errno!(e, "Failed to get file version of '{from}'"),
    })?;
    let b = get_file_version(fd_to).map_err(|e| match e {
        Errno::ESRCH => log_full_errno_field!(
            LOG_INFO,
            e,
            "Skipping \"{to}\", it's owned by another boot loader (no version info found)."
        ),
        e => log_error_errno!(e, "Failed to get file version of '{to}'"),
    })?;
    if !same_product(&a, &b) {
        log_info!("Skipping \"{to}\", it's owned by another boot loader.");
        return Err(Errno::ESRCH);
    }

    let r = compare_version(&a, &b);
    let operator = match r {
        Ordering::Less => "<",
        Ordering::Equal => "==",
        Ordering::Greater => ">",
    };
    log_debug!("Comparing versions: \"{a}\" {operator} \"{b}\"");
    match r {
        Ordering::Less => {
            log_warning!("Skipping \"{to}\", newer boot loader version in place already.")
        }
        Ordering::Equal => {
            log_info!("Skipping \"{to}\", same boot loader version in place already.")
        }
        Ordering::Greater => return Ok(()),
    }
    Err(Errno::ESTALE)
}

/// A file that takes the place of another one when it is complete. It is deleted if that does not happen.
pub struct Tmpfile<'a> {
    pub fd: OwnedFd,
    dir_fd: BorrowedFd<'a>,
    name: Option<String>,
    filename: String,
}

impl<'a> Tmpfile<'a> {
    pub fn create(dir_fd: BorrowedFd<'a>, filename: &str) -> Result<Self> {
        let flags = OFlag::O_WRONLY | OFlag::O_CLOEXEC;
        let (fd, name) = open_tmpfile_linkable_at(dir_fd, filename, flags)?;
        Ok(Self {
            fd,
            dir_fd,
            name,
            filename: filename.to_owned(),
        })
    }

    pub fn link(mut self, flags: LinkTmpfileFlags) -> Result {
        link_tmpfile_at(
            self.fd.as_fd(),
            self.dir_fd,
            self.name.as_deref(),
            &self.filename,
            flags,
        )?;
        self.name = None;
        Ok(())
    }
}

impl Drop for Tmpfile<'_> {
    fn drop(&mut self) {
        if let Some(name) = &self.name {
            let _ = unlinkat(self.dir_fd, name.as_str(), UnlinkatFlags::NoRemoveDir);
        }
    }
}

struct Source<'a> {
    path: &'a str,
    fd: BorrowedFd<'a>,
}

struct Destination<'a> {
    path: &'a str,
    parent_fd: BorrowedFd<'a>,
    filename: &'a str,
    /// What is there now
    fd: Option<BorrowedFd<'a>>,
}

fn copy_file_with_version_check(
    source: &Source<'_>,
    dest: &Destination<'_>,
    force: bool,
) -> Result {
    let (source_path, dest_path) = (source.path, dest.path);
    if let Some(dest_fd) = dest.fd
        && !force
    {
        version_check(source.fd, source_path, dest_fd, dest_path)?;
    }

    let t = Tmpfile::create(dest.parent_fd, dest.filename)
        .map_err(|e| log_error_errno!(e, "Failed to open \"{dest_path}\" for writing"))?;
    copy_bytes(source.fd, t.fd.as_fd(), u64::MAX, CopyFlags::SEEK0_SOURCE).map_err(|e| {
        log_error_errno!(
            e,
            "Failed to copy data from \"{source_path}\" to \"{dest_path}\""
        )
    })?;
    let _ = copy_times(source.fd, t.fd.as_fd(), CopyFlags::empty());
    let _ = fchmod(&t.fd, Mode::from_bits_truncate(0o644));
    t.link(LinkTmpfileFlags::REPLACE | LinkTmpfileFlags::SYNC)
        .map_err(|e| {
            log_error_errno!(
                e,
                "Failed to move data from \"{source_path}\" to \"{dest_path}\""
            )
        })?;
    log_info!("Copied \"{source_path}\" to \"{dest_path}\".");
    Ok(())
}

const DIRECTORY: ChaseFlags = ChaseFlags::PROHIBIT_SYMLINKS.union(ChaseFlags::MUST_BE_DIRECTORY);
const MKDIR: ChaseFlags = DIRECTORY.union(ChaseFlags::MKDIR_0755);

/// Opens a directory below `fd` with `O_PATH`.
fn chase_directory(fd: BorrowedFd<'_>, path: &str, flags: ChaseFlags) -> Result<OwnedFd> {
    chaseat(fd, fd, path, flags)?.fd.ok_or(Errno::EBADF)
}

fn mkdir_one(root: &str, root_fd: BorrowedFd<'_>, path: &str) -> Result {
    let p = path_join(&[root, path]);
    chase_directory(root_fd, path, MKDIR)
        .map_err(|e| log_error_errno!(e, "Failed to create \"{p}\""))?;
    log_info!("Created directory \"{p}\".");
    Ok(())
}

// Parents come first.
const ESP_SUBDIRS: &[&str] = &["EFI", "EFI/systemd", "EFI/BOOT", "loader", "loader/keys"];
const DOLLAR_BOOT_SUBDIRS: &[&str] = &["loader", "loader/entries", "EFI", "EFI/Linux"];

fn create_subdirs(root: &str, root_fd: BorrowedFd<'_>, subdirs: &[&str]) -> Result {
    subdirs.iter().try_for_each(|i| mkdir_one(root, root_fd, i))
}

fn open_regular(dir_fd: BorrowedFd<'_>, name: &str, flags: OFlag) -> Result<Option<OwnedFd>> {
    let flags = OFlag::O_RDONLY | OFlag::O_CLOEXEC | flags;
    match xopenat_full(dir_fd, name, flags, XOpenFlags::REGULAR, 0) {
        Err(Errno::ENOENT) => Ok(None),
        r => r.map(Some),
    }
}

/// The names of the EFI programs in a directory.
fn efi_programs(d: &mut Dir) -> Vec<String> {
    let entries = read_entries(d).unwrap_or_default();
    let names = entries
        .iter()
        .map(|de| de.name.to_string_lossy().into_owned());
    names
        .filter(|name| endswith_no_case(name, ".efi").is_some())
        .collect()
}

fn open_efi_boot(c: &InstallContext, j: &str) -> Result<Option<(String, Dir)>> {
    match chase_and_opendirat_full(c.esp_fd(), c.esp_fd(), "/EFI/BOOT", DIRECTORY) {
        Err(Errno::ENOENT) => Ok(None),
        r => r
            .map(Some)
            .map_err(|e| log_error_errno!(e, "Failed to open directory \"{j}/EFI/BOOT\"")),
    }
}

const PROGRAM_FLAGS: OFlag = OFlag::O_NONBLOCK
    .union(OFlag::O_NOCTTY)
    .union(OFlag::O_NOFOLLOW);

/// Updates copies of us that somebody made under other names, shim's `grubx64.efi` for example.
fn update_efi_boot_binaries(
    c: &InstallContext,
    source: &Source<'_>,
    ignore_filename: &str,
) -> Result {
    let j = c.esp_full();
    let Some((_, mut d)) = open_efi_boot(c, &j)? else {
        return Ok(());
    };

    let mut ret = Ok(());
    for name in efi_programs(&mut d) {
        if name.eq_ignore_ascii_case(ignore_filename) {
            continue;
        }
        let fd = open_regular(d.as_fd(), &name, PROGRAM_FLAGS)
            .and_then(|fd| fd.ok_or(Errno::ENOENT))
            .map_err(|e| log_error_errno!(e, "Failed to open \"{j}/{name}\" for reading"))?;
        match pe_is_native_fd(fd.as_fd()) {
            Ok(true) => {}
            Ok(false) => continue,
            Err(e) => {
                log_warning_errno!(
                    e,
                    "Failed to detect if \"{j}/{name}\" is for native architecture, ignoring"
                );
                continue;
            }
        }
        let dest_path = path_join(&[&j, "/EFI/BOOT", &name]);
        let dest = Destination {
            path: &dest_path,
            parent_fd: d.as_fd(),
            filename: &name,
            fd: Some(fd.as_fd()),
        };
        match copy_file_with_version_check(source, &dest, false) {
            Err(Errno::ESTALE | Errno::ESRCH) => {}
            r => gather(&mut ret, r),
        }
    }
    ret
}

/// Opens something in the image, or if there is none and that is fine, on the host.
fn open_source<T>(
    c: &InstallContext,
    path: &str,
    from_image: impl FnOnce(BorrowedFd<'_>) -> Result<T>,
    from_host: impl FnOnce() -> Result<T>,
) -> Result<T> {
    if matches!(c.install_source, InstallSource::Auto | InstallSource::Image) {
        match from_image(c.root.fd()) {
            Err(Errno::ENOENT) if c.install_source == InstallSource::Auto => {}
            r => {
                return r.map_err(|e| {
                    let root = c.root.path.as_deref().unwrap_or("(null)");
                    log_error_errno!(
                        e,
                        "Failed to resolve path '{path}' under directory '{root}'"
                    )
                });
            }
        }
    }
    from_host()
}

/// Keeps the old version if the firmware is known to start with it: that is one that works.
fn rotate_fallback(
    c: &InstallContext,
    dest: &Destination<'_>,
    dest_fd: BorrowedFd<'_>,
    arch_suffix: &str,
) -> Result {
    let fallback_name = format!("systemd-boot-fallback{arch_suffix}");
    let fallback_path = path_join(&[&c.esp_full(), "/EFI/systemd", &fallback_name]);

    if let Ok(Some(fallback_fd)) = open_regular(dest.parent_fd, &fallback_name, OFlag::empty())
        && let Ok(loader_info) = efi_get_variable_string(&efi_loader_variable("LoaderInfo"))
        && let Ok(fallback_version) = get_file_version(fallback_fd.as_fd())
        && same_product(&loader_info, &fallback_version)
        && compare_version(&loader_info, &fallback_version).is_eq()
    {
        // This is the one that was booted.
        return Ok(());
    }

    let source = Source {
        path: dest.path,
        fd: dest_fd,
    };
    let fallback = Destination {
        path: &fallback_path,
        parent_fd: dest.parent_fd,
        filename: &fallback_name,
        fd: None,
    };
    copy_file_with_version_check(&source, &fallback, true)
}

/// Copies one file to `/EFI/systemd/`, and a boot loader to `/EFI/BOOT/` as well.
fn copy_one_file(c: &InstallContext, name: &str, force: bool) -> Result {
    let dest_name = endswith_no_case(name, ".signed").unwrap_or(name);
    let sp = path_join(&[BOOTLIBDIR, name]);
    let flags = OFlag::O_RDONLY | OFlag::O_CLOEXEC;
    let (source_path, source_fd) = open_source(
        c,
        &sp,
        |root| chase_and_openat_full(root, root, &sp, ChaseFlags::MUST_BE_REGULAR, flags),
        || {
            chase(&sp, None, ChaseFlags::MUST_BE_REGULAR)
                .and_then(|p| Ok((p.path, fd_reopen(p.fd.ok_or(Errno::EBADF)?.as_fd(), flags)?)))
                .map_err(|e| log_error_errno!(e, "Failed to resolve path '{sp}'"))
        },
    )?;
    let source = Source {
        path: &source_path,
        fd: source_fd.as_fd(),
    };

    let j = c.esp_full();
    let dest_parent_fd = chase_directory(c.esp_fd(), "/EFI/systemd", MKDIR).map_err(|e| {
        log_error_errno!(
            e,
            "Failed to resolve path '/EFI/systemd' under directory '{j}'"
        )
    })?;
    let dest_path = path_join(&[&j, "/EFI/systemd", dest_name]);
    let dest_fd = open_regular(dest_parent_fd.as_fd(), dest_name, OFlag::empty()).map_err(|e| {
        log_error_errno!(
            e,
            "Failed to open '{dest_name}' under '{j}/EFI/systemd' directory"
        )
    })?;
    let dest = Destination {
        path: &dest_path,
        parent_fd: dest_parent_fd.as_fd(),
        filename: dest_name,
        fd: dest_fd.as_ref().map(AsFd::as_fd),
    };

    let e = dest_name.strip_prefix("systemd-boot");
    let mut ret = match (e, dest.fd) {
        (Some(e), Some(dest_fd)) if !force => {
            version_check(source.fd, source.path, dest_fd, dest.path).and_then(|()| {
                if let Err(error) = rotate_fallback(c, &dest, dest_fd, e) {
                    log_warning_errno!(
                        error,
                        "Failed to back up sd-boot binary to fallback path, continuing"
                    );
                }
                copy_file_with_version_check(&source, &dest, true)
            })
        }
        _ => copy_file_with_version_check(&source, &dest, force),
    };

    // The name that firmware starts without having been told to.
    if let Some(e) = e {
        let boot_dot_efi = format!("BOOT{e}").to_ascii_uppercase();
        let parent_fd = chase_directory(c.esp_fd(), "/EFI/BOOT", MKDIR).map_err(|e| {
            log_error_errno!(
                e,
                "Failed to resolve path '/EFI/BOOT/' under directory '{j}'"
            )
        })?;
        let path = path_join(&[&j, "/EFI/BOOT", &boot_dot_efi]);
        let fd = open_regular(parent_fd.as_fd(), &boot_dot_efi, OFlag::empty()).map_err(|e| {
            log_error_errno!(
                e,
                "Failed to open '{boot_dot_efi}' under '{j}/EFI/BOOT' directory"
            )
        })?;
        let dest = Destination {
            path: &path,
            parent_fd: parent_fd.as_fd(),
            filename: &boot_dot_efi,
            fd: fd.as_ref().map(AsFd::as_fd),
        };
        gather(
            &mut ret,
            copy_file_with_version_check(&source, &dest, force),
        );

        // Not those that somebody else put there, when this is a new installation.
        if !force {
            gather(
                &mut ret,
                update_efi_boot_binaries(c, &source, &boot_dot_efi),
            );
        }
    }
    ret
}

/// Without an architecture all of them are installed.
fn install_binaries(c: &InstallContext, arch: &str) -> Result {
    let r = open_source(
        c,
        BOOTLIBDIR,
        |root| {
            chase_and_opendirat_full(root, root, BOOTLIBDIR, ChaseFlags::MUST_BE_DIRECTORY)
                .map(Some)
        },
        || {
            let flags = ChaseFlags::MUST_BE_DIRECTORY;
            let r = chase(BOOTLIBDIR, None, flags).and_then(|p| {
                let flags = OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC;
                let fd = fd_reopen(p.fd.ok_or(Errno::EBADF)?.as_fd(), flags)?;
                Ok(Some((p.path, Dir::from_fd(fd)?)))
            });
            match r {
                Err(Errno::ENOENT) if c.graceful => {
                    log_debug!("Source directory '{BOOTLIBDIR}' does not exist, ignoring.");
                    Ok(None)
                }
                r => r.map_err(|e| log_error_errno!(e, "Failed to resolve path '{BOOTLIBDIR}'")),
            }
        },
    )?;
    let Some((source_path, mut d)) = r else {
        return Ok(());
    };

    let suffix = format!("{arch}.efi");
    let suffix_signed = format!("{arch}.efi.signed");
    let mut r = Ok(());
    let entries = read_entries(&mut d)
        .map_err(|e| log_error_errno!(e, "Failed to read \"{source_path}\""))?;
    for de in entries {
        let name = de.name.to_string_lossy();
        if endswith_no_case(&name, &suffix).is_some() {
            // The signed one takes its place.
            let s = format!("{name}.signed");
            if faccessat(&d, s.as_str(), AccessFlags::F_OK, AtFlags::empty()).is_ok() {
                continue;
            }
        } else if endswith_no_case(&name, &suffix_signed).is_none() {
            continue;
        }

        match copy_one_file(c, &name, c.operation == InstallOperation::New) {
            // That we do not have to do anything is only worth an error if we were told to.
            Err(Errno::ESTALE | Errno::ESRCH) if c.graceful => {}
            k => gather(&mut r, k),
        }
    }
    r
}

/// Writes a file in `loader/`, unless it is there.
fn install_loader_file(fd: BorrowedFd<'_>, j: &str, name: &str, contents: &str) -> Result {
    let dir_fd = chase_directory(fd, "loader", MKDIR)
        .map_err(|e| log_error_errno!(e, "Failed to open '/loader/' directory below '{j}'"))?;
    match faccessat(
        &dir_fd,
        name,
        AccessFlags::F_OK,
        AtFlags::AT_SYMLINK_NOFOLLOW,
    ) {
        Ok(()) => return Ok(()),
        Err(Errno::ENOENT) => {}
        Err(e) => {
            return Err(log_error_errno!(
                e,
                "Failed to check if '/loader/{name}' exists below '{j}'"
            ));
        }
    }

    let failed = |e| log_error_errno!(e, "Failed to open '{j}/loader/{name}' for writing");
    let t = Tmpfile::create(dir_fd.as_fd(), name).map_err(failed)?;
    loop_write(t.fd.as_fd(), contents).map_err(failed)?;
    match t.link(LinkTmpfileFlags::SYNC) {
        Err(Errno::EEXIST) => Ok(()),
        r => r.map_err(|e| log_error_errno!(e, "Failed to move '{j}/loader/{name}' into place")),
    }
}

fn install_loader_config(c: &InstallContext) -> Result {
    let mut contents = "#timeout 3\n#console-mode keep\n".to_owned();
    if c.make_entry_directory == Some(true) {
        contents += &format!("default {}-*\n", c.token());
    }
    install_loader_file(c.esp_fd(), &c.esp_full(), "loader.conf", &contents)
}

fn install_loader_specification(c: &InstallContext) -> Result {
    install_loader_file(
        c.dollar_boot().fd.as_fd(),
        &c.dollar_boot_full(),
        "entries.srel",
        "type1\n",
    )
}

fn install_entry_directory(c: &InstallContext) -> Result {
    if c.make_entry_directory != Some(true) {
        return Ok(());
    }
    mkdir_one(&c.dollar_boot_full(), c.dollar_boot().fd.as_fd(), c.token())
}

/// Later installations of kernels have to use the same token.
fn install_entry_token(c: &InstallContext) -> Result {
    if c.make_entry_directory != Some(true) && c.entry_token.kind == BootEntryTokenType::MachineId {
        return Ok(());
    }
    let confdir =
        secure_getenv("KERNEL_INSTALL_CONF_ROOT").unwrap_or_else(|| "/etc/kernel/".to_owned());
    let j = path_join(&[c.root.prefix(), &confdir]);
    let flags = ChaseFlags::MKDIR_0755 | ChaseFlags::MUST_BE_DIRECTORY;
    let dfd = chase_directory(c.root.fd(), &confdir, flags)
        .map_err(|e| log_error_errno!(e, "Failed to open '{j}'"))?;
    let flags = WriteStringFileFlags::CREATE
        | WriteStringFileFlags::ATOMIC
        | WriteStringFileFlags::MKDIR_0755;
    write_string_file_at(dfd.as_fd(), "entry-token", c.token(), flags).map_err(|e| {
        log_error_errno!(
            e,
            "Failed to write entry token '{}' to '{j}/entry-token'",
            c.token()
        )
    })
}

/// `$SOURCE_DATE_EPOCH` is for reproducible images.
fn source_date_epoch_or_now() -> u64 {
    secure_getenv("SOURCE_DATE_EPOCH")
        .and_then(|e| {
            safe_atou64(&e)
                .map_err(|error| {
                    log_debug_errno!(error, "Failed to parse $SOURCE_DATE_EPOCH, ignoring")
                })
                .ok()
        })
        .and_then(|t| t.checked_mul(USEC_PER_SEC))
        .unwrap_or_else(|| now(libc::CLOCK_REALTIME))
}

/// `EFI_TIME`
fn efi_timestamp() -> Result<[u8; 16]> {
    let tm = localtime_or_gmtime_usec(source_date_epoch_or_now(), true)
        .map_err(|e| log_error_errno!(e, "Failed to convert timestamp to calendar time"))?;
    let mut t = [0; 16];
    t[..2].copy_from_slice(&((1900 + tm.tm_year) as u16).to_ne_bytes());
    for (at, value) in [
        (2, tm.tm_mon + 1),
        (3, tm.tm_mday),
        (4, tm.tm_hour),
        (5, tm.tm_min),
        (6, tm.tm_sec),
    ] {
        t[at] = value as u8;
    }
    Ok(t)
}

/// GUIDs in the order of the firmware
const EFI_GLOBAL_VARIABLE: [u8; 16] = [
    0x61, 0xdf, 0xe4, 0x8b, 0xca, 0x93, 0xd2, 0x11, 0xaa, 0x0d, 0x00, 0xe0, 0x98, 0x03, 0x2b, 0x8c,
];
const EFI_IMAGE_SECURITY_DATABASE_GUID: [u8; 16] = [
    0xcb, 0xb2, 0x19, 0xd7, 0x3a, 0x3d, 0x96, 0x45, 0xa3, 0xbc, 0xda, 0xd0, 0x0e, 0x67, 0x65, 0x6f,
];
const EFI_CERT_X509_GUID: [u8; 16] = [
    0xa1, 0x59, 0xc0, 0xa5, 0xe4, 0x94, 0xa7, 0x4a, 0x87, 0xb5, 0xab, 0x15, 0x5c, 0x2b, 0xf0, 0x72,
];
const EFI_CERT_TYPE_PKCS7_GUID: [u8; 16] = [
    0x9d, 0xd2, 0xaf, 0x4a, 0xdf, 0x68, 0xee, 0x49, 0x8a, 0xa9, 0x34, 0x7d, 0x37, 0x56, 0x65, 0xa7,
];

/// `EFI_SIGNATURE_LIST` with one certificate, whose owner is null.
fn signature_list(dercert: &[u8]) -> Vec<u8> {
    const HEADER: usize = 16 + 3 * 4;
    let signature_size = 16 + dercert.len();
    [
        &EFI_CERT_X509_GUID[..],
        &((HEADER + signature_size) as u32).to_ne_bytes(),
        &0u32.to_ne_bytes(),
        &(signature_size as u32).to_ne_bytes(),
        &[0; 16],
        dercert,
    ]
    .concat()
}

/// `EFI_VARIABLE_AUTHENTICATION_2`
fn authentication(timestamp: &[u8], sig: &[u8]) -> Vec<u8> {
    const WIN_CERT_TYPE_EFI_GUID: u16 = 0x0ef1;
    const REVISION: u16 = 0x0200;
    const HEADER: usize = 4 + 2 + 2 + 16;
    [
        timestamp,
        &((HEADER + sig.len()) as u32).to_ne_bytes(),
        &REVISION.to_ne_bytes(),
        &WIN_CERT_TYPE_EFI_GUID.to_ne_bytes(),
        &EFI_CERT_TYPE_PKCS7_GUID,
        sig,
    ]
    .concat()
}

/// Writes files with our certificate, from which sd-boot sets up Secure Boot.
fn install_secure_boot_auto_enroll(c: &InstallContext) -> Result {
    let Some((certificate, private_key)) = &c.secure_boot else {
        return Ok(());
    };
    let siglist = signature_list(&x509_to_der(certificate, LOG_ERR)?);

    let j = c.esp_full();
    let keys_fd = chase_directory(c.esp_fd(), "loader/keys/auto", MKDIR)
        .map_err(|e| log_error_errno!(e, "Failed to chase /loader/keys/auto/ below '{j}'"))?;

    let timestamp = efi_timestamp()?;
    let attrs = EFI_VARIABLE_NON_VOLATILE
        | EFI_VARIABLE_BOOTSERVICE_ACCESS
        | EFI_VARIABLE_RUNTIME_ACCESS
        | EFI_VARIABLE_TIME_BASED_AUTHENTICATED_WRITE_ACCESS;
    for (db, guid) in [
        ("PK", EFI_GLOBAL_VARIABLE),
        ("KEK", EFI_GLOBAL_VARIABLE),
        ("db", EFI_IMAGE_SECURITY_DATABASE_GUID),
    ] {
        // What the firmware checks: name, vendor, attributes, time and value of the variable.
        let name: Vec<_> = utf8_to_utf16(db)
            .into_iter()
            .flat_map(u16::to_ne_bytes)
            .collect();
        let signed = [&name[..], &guid, &attrs.to_ne_bytes(), &timestamp, &siglist].concat();
        let sig = pkcs7_sign_detached(certificate, private_key, &signed, LOG_ERR)?;

        let filename = format!("{db}.auth");
        let t = Tmpfile::create(keys_fd.as_fd(), &filename).map_err(|e| {
            log_error_errno!(
                e,
                "Failed to open secure boot auto-enrollment file for writing"
            )
        })?;
        for (data, what) in [
            (
                authentication(&timestamp, &sig),
                "authentication descriptor",
            ),
            (siglist.clone(), "signature list"),
        ] {
            loop_write(t.fd.as_fd(), data).map_err(|e| {
                log_error_errno!(
                    e,
                    "Failed to write {what} to secure boot auto-enrollment file"
                )
            })?;
        }
        t.link(LinkTmpfileFlags::SYNC)
            .map_err(|e| log_error_errno!(e, "Failed to link secure boot auto-enrollment file"))?;
        log_info!(
            "Secure boot auto-enrollment file '{j}/loader/keys/auto/{filename}' successfully written."
        );
    }
    Ok(())
}

fn same_entry(id: u16, uuid: Id128, path: &str) -> bool {
    efi_get_boot_option(id).is_ok_and(|o| {
        o.partition == uuid && o.path.is_some_and(|opath| opath.eq_ignore_ascii_case(path))
    })
}

/// The number of an existing boot option and true, or a free number and false.
fn find_slot(uuid: Id128, path: &str) -> Result<(u16, bool)> {
    let options = efi_get_boot_options()?;
    if let Some(id) = options.iter().find(|id| same_entry(**id, uuid, path)) {
        return Ok((*id, true));
    }
    let free = options
        .iter()
        .zip(0u16..)
        .find(|(id, i)| **id != *i)
        .map(|(_, i)| i);
    match free {
        Some(i) => Ok((i, false)),
        None if options.len() >= 0xffff => Err(Errno::ENOSPC),
        None => Ok((options.len() as u16, false)),
    }
}

/// Puts the option after another one if that is given, else to the front, or if this is an update to the end. An update
/// does not change the place of an option.
fn insert_into_order(c: &InstallContext, slot: u16, after_slot: Option<u16>) -> Result {
    let new = c.operation == InstallOperation::New;
    let mut order = efi_get_boot_order().unwrap_or_default();
    if let Some(i) = order.iter().position(|o| *o == slot) {
        if i == 0 || !new || after_slot.is_some() {
            return Ok(());
        }
        order.remove(i);
        order.insert(0, slot);
        return efi_set_boot_order(&order);
    }

    let at = match after_slot {
        Some(after) => order
            .iter()
            .position(|o| *o == after)
            .map(|i| i + 1)
            .unwrap_or_else(|| {
                log_warning!(
                    "Boot entry {after:04x} not found in BootOrder, appending new entry at the end."
                );
                order.len()
            }),
        None if new => 0,
        None => order.len(),
    };
    order.insert(at, slot);
    efi_set_boot_order(&order)
}

fn remove_from_order(slot: u16) -> Result {
    let mut order = efi_get_boot_order()?;
    let Some(i) = order.iter().position(|o| *o == slot) else {
        return Ok(());
    };
    order.remove(i);
    efi_set_boot_order(&order)
}

/// Which disk this is tells several of the same installation apart.
fn pick_efi_boot_option_description(args: &Args, esp_fd: BorrowedFd<'_>) -> String {
    let b = args
        .efi_boot_option_description
        .as_deref()
        .unwrap_or("Linux Boot Manager");
    if !args.efi_boot_option_description_with_device {
        return b.to_owned();
    }

    let disk = get_block_device_fd(esp_fd)
        .and_then(|d| block_get_whole_disk(d.ok_or(Errno::ENOTBLK)?))
        .and_then(|d| Device::new_from_devnum('b', d))
        .map_err(|e| log_debug_errno!(e, "Failed to find backing device of ESP"));
    let serial = disk.and_then(|d| {
        d.property_value("ID_SERIAL").map_err(|e| {
            log_debug_errno!(e, "Unable to read ID_SERIAL field of backing device of ESP")
        })
    });
    let Ok(serial) = serial else {
        return b.to_owned();
    };
    let j = format!("{b} ({serial})");
    if j.len() > EFI_BOOT_OPTION_DESCRIPTION_MAX {
        log_debug!(
            "Boot option string suffixed with device serial would be too long, skipping: {j}"
        );
        return b.to_owned();
    }
    j
}

/// Returns the number of the boot option, `None` if the file is not there or the firmware does not let us.
fn install_boot_option(
    args: &Args,
    c: &InstallContext,
    path: &str,
    description: &str,
    require_existing: bool,
    after_slot: Option<u16>,
) -> Result<Option<u16>> {
    let flags = ChaseFlags::PROHIBIT_SYMLINKS | ChaseFlags::MUST_BE_REGULAR;
    match chase_and_accessat(c.esp_fd(), c.esp_fd(), path, flags, libc::F_OK) {
        Ok(()) => {}
        Err(Errno::ENOENT) if require_existing => return Ok(None),
        Err(Errno::ENOENT) => {}
        Err(e) => {
            let (j, path) = (c.esp_full(), skip_leading_slash(path));
            return Err(log_error_errno!(e, "Cannot access \"{j}/{path}\""));
        }
    }

    let (level, skip) = if c.graceful {
        (if args.quiet { LOG_DEBUG } else { LOG_INFO }, ", skipping")
    } else {
        (LOG_ERR, "")
    };
    let unless_graceful = |e| if c.graceful { Ok(None) } else { Err(e) };

    let (slot, existing) = match find_slot(c.esp.uuid, path) {
        Ok(found) => found,
        Err(e @ Errno::ENOENT) => {
            log_full!(
                level,
                "Failed to access EFI variables{skip}. Is the \"efivarfs\" filesystem mounted?"
            );
            return unless_graceful(e);
        }
        Err(e) => {
            log_full_errno!(level, e, "Failed to determine current boot order{skip}");
            return unless_graceful(e);
        }
    };

    if c.operation == InstallOperation::New || !existing {
        let partition = EfiPartition {
            part: c.esp.part,
            start: c.esp.pstart,
            size: c.esp.psize,
            uuid: c.esp.uuid,
        };
        if let Err(e) = efi_add_boot_option(slot, description, &partition, path) {
            log_full_errno!(level, e, "Failed to create EFI Boot variable entry{skip}");
            return unless_graceful(e);
        }
        log_info!(
            "{} EFI boot entry \"{description}\".",
            if existing { "Updated" } else { "Created" }
        );
    }
    insert_into_order(c, slot, after_slot)?;
    Ok(Some(slot))
}

fn are_we_installed(c: &InstallContext) -> Result<bool> {
    let p = path_join(&[&c.esp.path, "/EFI/systemd"]);
    let flags = OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_DIRECTORY;
    let fd = match chase_and_openat(c.esp_fd(), c.esp_fd(), "/EFI/systemd", DIRECTORY, flags) {
        Err(Errno::ENOENT) => return Ok(false),
        r => r.map_err(|e| log_error_errno!(e, "Failed to open '{p}'"))?,
    };
    log_debug!(
        "Checking whether '{p}' contains any files{}",
        glyph(Glyph::Ellipsis)
    );
    match dir_is_empty_at(fd.as_fd(), "", false) {
        Err(Errno::ENOENT) => Ok(false),
        r => r
            .map(|empty| !empty)
            .map_err(|e| log_error_errno!(e, "Failed to check whether '{p}' contains any files")),
    }
}

fn load_secure_boot_auto_enroll(args: &mut Args) -> Result<Option<(X509, PrivateKey)>> {
    if !args.secure_boot_auto_enroll {
        return Ok(None);
    }
    let absolute = |path: Option<String>| {
        let path = path.unwrap_or_default();
        parse_path_argument(&path, false).map(|p| p.unwrap_or(path))
    };

    let mut path = args.certificate.clone().unwrap_or_default();
    if args.certificate_source.kind == CertificateSourceType::File {
        path = absolute(args.certificate.take())?;
    }
    let certificate = openssl_load_x509_certificate(&args.certificate_source, &path)
        .map_err(|e| log_error_errno!(e, "Failed to load X.509 certificate from {path}"))?;

    let mut path = args.private_key.clone().unwrap_or_default();
    if args.private_key_source.kind == KeySourceType::File {
        path = absolute(args.private_key.take())?;
    }
    let request = AskPasswordRequest {
        id: Some("bootctl-private-key-pin"),
        keyring: Some(&path),
        credential: Some("bootctl.private-key-pin"),
        until: USEC_INFINITY,
        ..Default::default()
    };
    let private_key =
        openssl_load_private_key_with_request(&args.private_key_source, &path, &request)
            .map_err(|e| log_error_errno!(e, "Failed to load private key from {path}"))?;
    Ok(Some((certificate, private_key)))
}

fn install_variables(args: &Args, c: &InstallContext, arch: &str) -> Result {
    let path = format!("/EFI/systemd/systemd-boot{arch}.efi");
    let description = pick_efi_boot_option_description(args, c.esp_fd());
    let Some(primary_slot) = install_boot_option(args, c, &path, &description, true, None)? else {
        return Ok(());
    };

    // This is there before the file is, which only an update creates.
    let path = format!("/EFI/systemd/systemd-boot-fallback{arch}.efi");
    let mut description = format!("Fallback {description}");
    if description.len() > EFI_BOOT_OPTION_DESCRIPTION_MAX {
        description.truncate(description.floor_char_boundary(EFI_BOOT_OPTION_DESCRIPTION_MAX));
    }
    install_boot_option(args, c, &path, &description, false, Some(primary_slot)).map(drop)
}

fn run_install(args: &mut Args, c: &mut InstallContext) -> Result {
    if c.operation == InstallOperation::Update && !are_we_installed(c)? {
        log_debug!("Skipping update because sd-boot is not installed in the ESP.");
        return Ok(());
    }
    settle_make_entry_directory(args, c)?;

    let arch = if args.arch_all { "" } else { get_efi_arch() };
    let new = c.operation == InstallOperation::New;
    {
        let _umask = UmaskGuard::new(0o002);
        if new {
            // The operating system may have files in these directories already, so they stay if something fails.
            create_subdirs(&c.esp_full(), c.esp_fd(), ESP_SUBDIRS)?;
            create_subdirs(
                &c.dollar_boot_full(),
                c.dollar_boot().fd.as_fd(),
                DOLLAR_BOOT_SUBDIRS,
            )?;
        }
        install_binaries(c, arch)?;
        if new {
            install_loader_config(c)?;
            install_entry_directory(c)?;
            install_entry_token(c)?;
            if args.install_random_seed && c.root.path.is_none() {
                install_random_seed(args, &c.esp.path, c.esp_fd())?;
            }
            install_secure_boot_auto_enroll(c)?;
        }
        install_loader_specification(c)?;
    }
    let _ = sync_everything(args);

    if !should_touch_install_variables(c) {
        return Ok(());
    }
    if args.arch_all {
        log_info!("Not changing EFI variables with --all-architectures.");
        return Ok(());
    }
    install_variables(args, c, arch)
}

pub fn verb_install(argv: &[String], _: usize, args: &mut Args) -> Result<i32> {
    let operation = if argv[0] == "install" {
        InstallOperation::New
    } else {
        InstallOperation::Update
    };
    let Some(mut c) = InstallContext::from_cmdline(args, operation)? else {
        log_debug!("No ESP found and operating in graceful mode, skipping.");
        return Ok(0);
    };
    c.secure_boot = load_secure_boot_auto_enroll(args)?;
    run_install(args, &mut c).map(|()| 0)
}

/// Removes what is ours from `/EFI/BOOT/`.
fn remove_boot_efi(c: &InstallContext) -> Result {
    let w = c.esp_full();
    let Some((p, mut d)) = open_efi_boot(c, &w)? else {
        return Ok(());
    };
    let j = path_join(&[&w, &p]);

    let mut n = 0;
    for name in efi_programs(&mut d) {
        let z = path_join(&[&j, &name]);
        let fd = open_regular(d.as_fd(), &name, PROGRAM_FLAGS)
            .map_err(|e| log_error_errno!(e, "Failed to open '{z}' for reading"))?;
        let Some(fd) = fd else { continue };
        match pe_is_native_fd(fd.as_fd()) {
            Ok(true) => {}
            Ok(false) => continue,
            Err(e) => {
                log_warning_errno!(
                    e,
                    "Failed to detect if '{z}' is native architecture, ignoring"
                );
                continue;
            }
        }
        match get_file_version(fd.as_fd()) {
            Ok(v) if v.starts_with("systemd-boot ") => {}
            Ok(_) | Err(Errno::ESRCH) => continue,
            Err(e) => {
                log_warning_errno!(e, "Failed to get file version of '{name}', skipping");
                continue;
            }
        }
        unlinkat(&d, name.as_str(), UnlinkatFlags::NoRemoveDir)
            .map_err(|e| log_error_errno!(e, "Failed to remove '{z}'"))?;
        log_info!("Removed '{z}'.");
        n += 1;
    }
    log_debug!("Removed {n} EFI binaries from '{j}'.");
    Ok(())
}

/// Directories only if they are empty.
fn unlink_inode(root: &str, root_fd: BorrowedFd<'_>, path: &str, how: UnlinkatFlags) -> Result {
    let p = path_join(&[root, path]);
    match chase_and_unlinkat(root_fd, root_fd, path, ChaseFlags::PROHIBIT_SYMLINKS, how) {
        Err(e @ (Errno::ENOENT | Errno::ENOTEMPTY)) => {
            log_debug_errno!(e, "Failed to remove '{p}'");
            return Ok(());
        }
        r => r.map_err(|e| log_error_errno!(e, "Failed to remove '{p}'"))?,
    };
    let directory = if matches!(how, UnlinkatFlags::RemoveDir) {
        "directory "
    } else {
        ""
    };
    log_info!("Removed {directory}\"{p}\".");
    Ok(())
}

fn remove_binaries(c: &InstallContext) -> Result {
    let p = path_join(&[c.root.prefix(), "/EFI/systemd"]);
    let mut r = match chase_directory(c.esp_fd(), "EFI", DIRECTORY) {
        Ok(efi_fd) => rm_rf_at(
            efi_fd.as_fd(),
            "systemd",
            RemoveFlags::ROOT | RemoveFlags::PHYSICAL | RemoveFlags::MISSING_OK,
        ),
        Err(Errno::ENOENT) => Ok(()),
        Err(e) => return Err(log_error_errno!(e, "Failed to remove '{p}'")),
    };
    gather(&mut r, remove_boot_efi(c));
    r
}

fn remove_boot_option(uuid: Id128, path: &str) -> Result {
    let Ok((slot, true)) = find_slot(uuid, path) else {
        return Ok(());
    };
    efi_remove_boot_option(slot)?;
    remove_from_order(slot)
}

fn remove_loader_variables() -> Result {
    let mut r = Ok(());
    // Only those that sd-boot writes itself or that are set with bootctl, but not those that tell about this boot.
    for name in [
        "LoaderConfigConsoleMode",
        "LoaderConfigTimeout",
        "LoaderConfigTimeoutOneShot",
        "LoaderEntryPreferred",
        "LoaderEntryDefault",
        "LoaderEntrySysFail",
        "LoaderEntryLastBooted",
        "LoaderEntryOneShot",
        "LoaderSystemToken",
    ] {
        let var = efi_loader_variable(name);
        match efi_set_variable(&var, &[]) {
            Err(Errno::ENOENT) => {}
            Err(q) => {
                gather(
                    &mut r,
                    Err(log_warning_errno!(q, "Failed to remove EFI variable {var}")),
                );
            }
            Ok(()) => log_info!("Removed EFI variable {var}."),
        }
    }
    r
}

fn remove_variables(uuid: Id128) -> Result {
    let mut r = Ok(());
    for name in ["systemd-boot", "systemd-boot-fallback"] {
        let path = format!("/EFI/systemd/{name}{}.efi", get_efi_arch());
        gather(&mut r, remove_boot_option(uuid, &path));
    }
    gather(&mut r, remove_loader_variables());
    r
}

pub fn verb_remove(_: &[String], _: usize, args: &mut Args) -> Result<i32> {
    let Some(mut c) = InstallContext::from_cmdline(args, InstallOperation::Remove)? else {
        log_debug!("No ESP found and operating in graceful mode, skipping.");
        return Ok(0);
    };
    settle_make_entry_directory(args, &mut c)?;

    let mut r = remove_binaries(&c);
    let entry_directory = (c.make_entry_directory == Some(true)).then(|| c.token().to_owned());
    let mut remove = |root: &str, fd: BorrowedFd<'_>, files: &[&str], dirs: &[&[&str]]| {
        for file in files {
            gather(
                &mut r,
                unlink_inode(root, fd, file, UnlinkatFlags::NoRemoveDir),
            );
        }
        for dir in dirs.iter().flat_map(|d| d.iter().rev()) {
            gather(
                &mut r,
                unlink_inode(root, fd, dir, UnlinkatFlags::RemoveDir),
            );
        }
        if let Some(token) = &entry_directory {
            gather(
                &mut r,
                unlink_inode(root, fd, token, UnlinkatFlags::RemoveDir),
            );
        }
    };
    remove(
        &c.esp_full(),
        c.esp_fd(),
        &[
            "/loader/loader.conf",
            "/loader/random-seed",
            "/loader/entries.srel",
            "/loader/keys/auto/PK.auth",
            "/loader/keys/auto/KEK.auth",
            "/loader/keys/auto/db.auth",
        ],
        &[&["/loader/keys/auto"], ESP_SUBDIRS, DOLLAR_BOOT_SUBDIRS],
    );
    if let Some(xbootldr) = &c.xbootldr {
        let fd = xbootldr.fd.as_fd();
        remove(
            &c.dollar_boot_full(),
            fd,
            &["/loader/entries.srel"],
            &[DOLLAR_BOOT_SUBDIRS],
        );
    }
    let _ = sync_everything(args);

    if !should_touch_install_variables(&c) {
        return r.map(|()| 0);
    }
    if args.arch_all {
        log_info!("Not changing EFI variables with --all-architectures.");
        return r.map(|()| 0);
    }
    remove_variables(c.esp.uuid).map(|()| 0)
}

pub fn verb_is_installed(_: &[String], _: usize, args: &mut Args) -> Result<i32> {
    let installed = match InstallContext::from_cmdline(args, InstallOperation::Test)? {
        Some(c) => are_we_installed(&c)?,
        None => {
            log_debug!("No ESP found and operating in graceful mode, claiming not installed.");
            false
        }
    };
    if !args.quiet {
        println!("{}", if installed { "yes" } else { "no" });
    }
    Ok(if installed {
        libc::EXIT_SUCCESS
    } else {
        libc::EXIT_FAILURE
    })
}

struct InstallParameters {
    operation: Option<InstallOperation>,
    graceful: bool,
    root: RootParameter,
    esp_path: Option<String>,
    xbootldr_path: Option<String>,
    entry_token_type: Option<BootEntryTokenType>,
    make_entry_directory: Option<bool>,
    touch_variables: Option<bool>,
}

static INSTALL_DISPATCH_TABLE: &[DispatchField<InstallParameters>] = sd_varlink::dispatch_table! {
    InstallParameters;
    "operation",          VariantType::String,  dispatch_install_operation,           operation,            json::MANDATORY;
    "graceful",           VariantType::Boolean, json::dispatch_bool,                  graceful,             0;
    "rootFileDescriptor", _,                    json::dispatch_uint32,                root.fd_index,        0;
    "rootDirectory",      VariantType::String,  json::dispatch_path,                  root.path,            0;
    "espPath",            VariantType::String,  json::dispatch_path,                  esp_path,             0;
    "xbootldrPath",       VariantType::String,  json::dispatch_path,                  xbootldr_path,        0;
    "bootEntryTokenType", VariantType::String,  dispatch_boot_entry_token_type,       entry_token_type,     0;
    "makeEntryDirectory", VariantType::Boolean, json::dispatch_tristate,              make_entry_directory, 0;
    "touchVariables",     VariantType::Boolean, json::dispatch_tristate,              touch_variables,      0;
};

fn dispatch_install_operation(
    name: &str,
    v: &Value,
    flags: DispatchFlags,
    target: &mut Option<InstallOperation>,
) -> Result {
    json::dispatch_enum(name, v, flags, target, InstallOperation::from_string)
}

pub fn vl_method_install(
    args: &mut Args,
    link: &Link<()>,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    let mut p = InstallParameters {
        operation: None,
        graceful: false,
        root: RootParameter::default(),
        esp_path: None,
        xbootldr_path: None,
        entry_token_type: None,
        make_entry_directory: None,
        touch_variables: None,
    };
    link.dispatch(parameters, INSTALL_DISPATCH_TABLE, &mut p)?;
    varlink_check_privileged_peer(link)?;

    let Some(operation @ (InstallOperation::New | InstallOperation::Update)) = p.operation else {
        return link.error_invalid_parameter_name("operation");
    };
    let root = p.root.open(link)?;
    let esp = match find_esp_and_warn_at(root.fd(), p.esp_path.as_deref(), Some(false)) {
        Err(Errno::ENOKEY) => return link.error("io.systemd.BootControl.NoESPFound", Value::NULL),
        r => r?,
    };
    let xbootldr =
        match find_xbootldr_and_warn_at(root.fd(), p.xbootldr_path.as_deref(), Some(false)) {
            Err(e @ Errno::ENOKEY) => {
                log_debug_errno_field!(e, "Didn't find an XBOOTLDR partition, using ESP as $BOOT.");
                None
            }
            r => Some(r?),
        };
    let kind = p.entry_token_type.unwrap_or(BootEntryTokenType::Auto);
    let mut c = InstallContext {
        operation,
        graceful: p.graceful,
        root,
        machine_id: Id128::NULL,
        install_layout: None,
        entry_token: BootEntryToken { kind, token: None },
        make_entry_directory: p.make_entry_directory,
        install_source: InstallSource::Host,
        esp,
        xbootldr,
        secure_boot: None,
        touch_variables: p.touch_variables,
    };
    match run_install(args, &mut c) {
        Err(Errno::EUNATCH) => link.error(
            "io.systemd.BootControl.BootEntryTokenUnavailable",
            Value::NULL,
        ),
        Err(e) => Err(e),
        Ok(()) => link.reply(Value::NULL),
    }
}
