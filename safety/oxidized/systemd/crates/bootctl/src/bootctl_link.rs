//! `src/bootctl/bootctl-link.c`: adds boot entries for a unified kernel image, one per profile, which make up a "commit".

use std::collections::BTreeSet;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};

use nix::fcntl::{AT_FDCWD, AtFlags, OFlag};
use nix::sys::stat::{Mode, fchmod};
use nix::unistd::{AccessFlags, UnlinkatFlags, faccessat, syncfs, unlinkat};
use sd_basic::chase::{ChaseFlags, chase_and_openat, chaseat};
use sd_basic::copy::{CopyFlags, copy_bytes, copy_times};
use sd_basic::efi_loader::{
    efi_loader_entry_name_valid, efi_loader_entry_resource_filename_valid,
    efi_loader_entry_title_valid,
};
use sd_basic::env_file::parse_env_data;
use sd_basic::env_util::secure_getenv;
use sd_basic::errno::errno_is_disk_space;
use sd_basic::fd_util::{XAT_FDROOT, fd_reopen, fd_verify_safe_flags};
use sd_basic::format_util::format_bytes;
use sd_basic::fs_util::{XOpenFlags, xopenat_full};
use sd_basic::id128::{Id128, errno_is_machine_id_unset, id128_get_machine_at};
use sd_basic::io_util::loop_write;
use sd_basic::log::LOG_WARNING;
use sd_basic::path_util::{path_extract_filename, path_join};
use sd_basic::recurse_dir::{RecurseDirFlags, readdir_all};
use sd_basic::stat_util::{fd_verify_regular, vfs_free_bytes};
use sd_basic::string_util::{VersionFlags, string_has_cc, version_is_valid};
use sd_basic::tmpfile_util::LinkTmpfileFlags;
use sd_basic::vpick::{PickFilter, PickFlags, path_pick};
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_debug_errno_field, log_error_errno,
    log_error_errno_field, log_full_errno_field, log_info, log_notice, log_warning,
    log_warning_errno,
};
use sd_boot_shared::boot_entry::{BootEntryToken, BootEntryTokenType, boot_entry_token_ensure_at};
use sd_boot_shared::bootspec::{
    BootEntrySource, UkiSections, boot_config_find_entry, boot_filename_extract_tries,
    bootspec_extract_osrelease, pe_find_uki_sections,
};
use sd_boot_shared::find_esp::{BootPartition, find_esp_and_warn_at, find_xbootldr_and_warn_at};
use sd_boot_shared::kernel_image::{KernelImageType, inspect_kernel};
use sd_shared::log_error_synthetic;
use sd_shared::parse_argument::parse_path_argument;
use sd_varlink::json::{self, Builder, DispatchField, DispatchFlags, Value, VariantType};
use sd_varlink::varlink_util::varlink_check_privileged_peer;
use sd_varlink::{Link, MethodFlags};

use crate::bootctl_install::Tmpfile;
use crate::bootctl_unlink::{boot_config_count_known_files, boot_entry_unlink};
use crate::bootctl_util::gather;
use crate::bootspec_util::{
    boot_config_find_oldest_commit, boot_config_load_and_select, boot_entry_make_commit_filename,
    boot_entry_parse_commit_filename, entry_commit_valid,
};
use crate::root::{Root, RootParameter};
use crate::{
    Args, KEEP_FREE_BYTES_DEFAULT, acquire_esp, acquire_xbootldr, dispatch_boot_entry_token_type,
};

const UNIFIED_PROFILES_MAX: u32 = 256;

enum Contents {
    File(OwnedFd),
    Data(Vec<u8>),
}

struct ExtraFile {
    filename: String,
    contents: Contents,
}

struct Kernel {
    filename: String,
    fd: OwnedFd,
}

/// Everything about the new entries but what they consist of.
struct LinkContext {
    root: Root,
    machine_id: Id128,
    entry_token: BootEntryToken,
    entry_title: Option<String>,
    entry_version: Option<String>,
    /// 0 for the next one that is free
    entry_commit: u64,
    extra: Vec<ExtraFile>,
    tries_left: Option<u32>,
    keep_free: u64,
    /// The result
    linked_ids: Vec<String>,
}

struct DollarBoot {
    source: BootEntrySource,
    /// Below the root
    path: String,
    fd: OwnedFd,
}

const REGULAR_FLAGS: OFlag = OFlag::O_RDONLY
    .union(OFlag::O_CLOEXEC)
    .union(OFlag::O_NONBLOCK)
    .union(OFlag::O_NOCTTY);

fn open_regular(dir_fd: BorrowedFd<'_>, path: &str, flags: OFlag) -> Result<OwnedFd> {
    xopenat_full(dir_fd, path, REGULAR_FLAGS | flags, XOpenFlags::REGULAR, 0)
}

fn link_context_acquire_dollar_boot(args: &mut Args, root: &Root) -> Result<DollarBoot> {
    let (source, p) = match acquire_xbootldr(args, Some(false))? {
        Some(p) => (BootEntrySource::Xbootldr, root.strip("XBOOTLDR", p)?),
        None => (
            BootEntrySource::Esp,
            root.strip("ESP", acquire_esp(args, Some(false), false)?)?,
        ),
    };
    Ok(DollarBoot {
        source,
        path: p.path,
        fd: p.fd,
    })
}

impl LinkContext {
    fn from_cmdline_common(args: &Args) -> Result<Self> {
        Ok(Self {
            root: Root::from_cmdline(args)?,
            machine_id: Id128::NULL,
            entry_token: args.entry_token.clone(),
            entry_title: args.entry_title.clone(),
            entry_version: args.entry_version.clone(),
            entry_commit: args.entry_commit,
            extra: Vec::new(),
            tries_left: args.tries_left,
            keep_free: args.keep_free,
            linked_ids: Vec::new(),
        })
    }

    fn token(&self) -> &str {
        self.entry_token.token.as_deref().unwrap_or_default()
    }
}

fn link_context_add_cmdline_extras(args: &Args, b: &mut LinkContext) -> Result {
    for x in &args.extras {
        let filename = path_extract_filename(x)
            .map_err(|e| log_error_errno!(e, "Failed to extract filename from path '{x}'"))?;
        if x.ends_with('/') {
            return Err(log_error_synthetic!(
                Errno::EISDIR,
                "Extra file path '{x}' does not refer to regular file."
            ));
        }
        let fd = open_regular(AT_FDCWD, x, OFlag::empty())
            .map_err(|e| log_error_errno!(e, "Failed to open '{x}'"))?;
        b.extra.push(ExtraFile {
            filename,
            contents: Contents::File(fd),
        });
    }
    Ok(())
}

fn validate_kernel(kernel_fd: BorrowedFd<'_>, filename: &str) -> Result {
    let k = inspect_kernel(kernel_fd, "").map_err(|e| match e {
        Errno::EBADMSG => log_error_errno_field!(e, "UKI '{filename}' is not valid."),
        e => log_error_errno!(e, "Failed to determine kernel image type of '{filename}'"),
    })?;
    if k.kind != KernelImageType::Uki {
        return Err(log_error_synthetic!(
            Errno::EOPNOTSUPP,
            "Image '{filename}' is not a UKI."
        ));
    }
    Ok(())
}

fn kernel_from_cmdline(kernel: &str) -> Result<Kernel> {
    let filename = path_extract_filename(kernel).map_err(|e| {
        log_error_errno!(e, "Failed to extract filename from kernel path '{kernel}'")
    })?;
    if !efi_loader_entry_resource_filename_valid(&filename) {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Kernel '{kernel}' is not suitable for reference in a boot menu entry."
        ));
    }
    let fd = open_regular(AT_FDCWD, kernel, OFlag::empty())
        .map_err(|e| log_error_errno!(e, "Failed to open kernel path '{kernel}'"))?;
    validate_kernel(fd.as_fd(), kernel)?;
    Ok(Kernel { filename, fd })
}

fn link_context_pick_entry_token(c: &mut LinkContext) -> Result {
    match id128_get_machine_at(c.root.fd()) {
        Err(e) if errno_is_machine_id_unset(e) => {}
        r => {
            c.machine_id = r.map_err(|e| log_error_errno!(e, "Failed to get machine-id"))?;
            log_debug!(
                "Loaded machine ID {} from '{}/etc/machine-id'.",
                c.machine_id,
                c.root.prefix()
            );
        }
    }
    let e = secure_getenv("KERNEL_INSTALL_CONF_ROOT");
    let rfd = if e.is_some() { XAT_FDROOT } else { c.root.fd() };
    boot_entry_token_ensure_at(rfd, e.as_deref(), c.machine_id, false, &mut c.entry_token)?;
    log_debug!("Using entry token: {}", c.token());
    Ok(())
}

/// Whether a file is there, without following symlinks.
fn exists(dir_fd: BorrowedFd<'_>, filename: &str) -> Result<bool> {
    match faccessat(
        dir_fd,
        filename,
        AccessFlags::F_OK,
        AtFlags::AT_SYMLINK_NOFOLLOW,
    ) {
        Ok(()) => Ok(true),
        Err(Errno::ENOENT) => Ok(false),
        Err(e) => Err(e),
    }
}

/// `None` if the file is there: it belongs to another commit as well.
fn begin_copy_file<'a>(
    contents: &Contents,
    filename: &str,
    target_dir_fd: BorrowedFd<'a>,
) -> Result<Option<Tmpfile<'a>>> {
    if exists(target_dir_fd, filename)
        .map_err(|e| log_error_errno!(e, "Failed to check if '{filename}' exists already"))?
    {
        log_info!("'{filename}' already in place, not copying.");
        return Ok(None);
    }

    let t = Tmpfile::create(target_dir_fd, filename)
        .map_err(|e| log_error_errno!(e, "Failed to create '{filename}'"))?;
    match contents {
        Contents::File(source_fd) => {
            copy_bytes(
                source_fd.as_fd(),
                t.fd.as_fd(),
                u64::MAX,
                CopyFlags::SEEK0_SOURCE,
            )
            .map_err(|e| log_error_errno!(e, "Failed to copy data into '{filename}'"))?;
            let _ = copy_times(source_fd.as_fd(), t.fd.as_fd(), CopyFlags::empty());
        }
        Contents::Data(data) => loop_write(t.fd.as_fd(), data)
            .map_err(|e| log_error_errno!(e, "Failed to write data into '{filename}'"))?,
    }
    let _ = fchmod(&t.fd, Mode::from_bits_truncate(0o644));
    Ok(Some(t))
}

fn begin_write_entry_file<'a>(
    c: &LinkContext,
    dollar_boot_path: &str,
    kernel_filename: &str,
    profile_nr: u32,
    texts: &UkiSections,
    loader_entries_dir_fd: BorrowedFd<'a>,
) -> Result<(String, Tmpfile<'a>)> {
    let os = bootspec_extract_osrelease(texts.osrelease.as_bytes()).map_err(|e| {
        log_error_errno_field!(
            e,
            "Failed to extract name/version/sort-key from os-release data from unified kernel image, refusing."
        )
    })?;
    let [profile_id, profile_title] = match &texts.profile {
        Some(text) => {
            parse_env_data(text.as_bytes(), ".profile", ["ID", "TITLE"]).map_err(|e| {
                log_error_errno!(e, "Failed to parse profile data from unified kernel image")
            })?
        }
        None => [None, None],
    };

    let version = [&c.entry_version, &os.image_version, &os.os_version_id]
        .into_iter()
        .flatten()
        .next();
    let version = version.map(String::as_str);
    let filename = boot_entry_make_commit_filename(
        c.token(),
        c.entry_commit,
        version,
        profile_nr,
        c.tries_left,
    )
    .map_err(|e| log_error_errno!(e, "Failed to generate filename for entry file"))?;
    if exists(loader_entries_dir_fd, &filename)
        .map_err(|e| log_error_errno!(e, "Failed to check if '{filename}' exists"))?
    {
        return Err(log_error_synthetic!(
            Errno::EEXIST,
            "Boot menu entry '{filename}' exists already, refusing."
        ));
    }
    log_info!(
        "Writing new boot menu entry '{dollar_boot_path}/loader/entries/{filename}' for profile {profile_nr}."
    );
    let t = Tmpfile::create(loader_entries_dir_fd, &filename)
        .map_err(|e| log_error_errno!(e, "Failed to create '{filename}'"))?;

    let name = c.entry_title.as_deref().unwrap_or(&os.good_name);
    let title = match profile_title.or(profile_id) {
        Some(profile) => format!("{name} ({profile})"),
        None if profile_nr > 0 => format!("{name} (Profile #{profile_nr})"),
        None => name.to_owned(),
    };

    // None of these may start a line of its own.
    let safe = |s: &str| !string_has_cc(s, "");
    if !safe(&title) {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Failed to generate valid title for new commit: {title}"
        ));
    }
    if !safe(kernel_filename) {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "UKI filename is not suitable for inclusion in new commit: {kernel_filename}"
        ));
    }

    let token = c.token();
    let version = version
        .filter(|v| !v.is_empty())
        .map_or(String::new(), |v| format!(".{v}"));
    let mut text = format!(
        "title {title}\nuki /{token}/{kernel_filename}\nversion {}{version}\n",
        c.entry_commit
    );
    if let Some(sort_key) = &os.good_sort_key {
        text += &format!("sort-key {sort_key}\n");
    }
    if profile_nr > 0 {
        text += &format!("profile {profile_nr}\n");
    }
    if c.machine_id != Id128::NULL {
        text += &format!("machine-id {}\n", c.machine_id);
    }
    for x in &c.extra {
        if !safe(&x.filename) {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "Extra filename is not suitable for inclusion in new commit: {}",
                x.filename
            ));
        }
        text += &format!("extra /{token}/{}\n", x.filename);
    }
    loop_write(t.fd.as_fd(), text)
        .map_err(|e| log_error_errno!(e, "Failed to write entry file"))?;
    Ok((filename, t))
}

fn finalize_file(filename: &str, t: Option<Tmpfile<'_>>) -> Result {
    let Some(t) = t else { return Ok(()) };
    t.link(LinkTmpfileFlags::REPLACE | LinkTmpfileFlags::SYNC)
        .map_err(|e| log_error_errno!(e, "Failed to move from '{filename}' into place"))?;
    log_info!("Installed '{filename}' into place.");
    Ok(())
}

/// One more than the highest number that is in use.
fn link_context_pick_entry_commit(
    c: &mut LinkContext,
    loader_entries_dir_fd: BorrowedFd<'_>,
) -> Result {
    if c.entry_commit != 0 {
        return Ok(());
    }
    let opened_fd = fd_reopen(loader_entries_dir_fd, OFlag::O_DIRECTORY | OFlag::O_CLOEXEC)
        .map_err(|e| log_error_errno!(e, "Failed to reopen loader entries dir"))?;
    let dentries = readdir_all(opened_fd.as_fd(), RecurseDirFlags::IGNORE_DOT)
        .map_err(|e| log_error_errno!(e, "Failed to read loader entries directory"))?;

    let mut m = 0;
    for de in dentries {
        let name = de.name.to_string_lossy();
        if !de.is_file() || !efi_loader_entry_name_valid(&name) {
            continue;
        }
        match boot_entry_parse_commit_filename(&name) {
            Ok((et, ec)) if et == c.token() => {
                log_debug!("Found existing commit {ec}.");
                m = m.max(ec);
            }
            Ok(_) => {}
            Err(e) => {
                log_debug_errno_field!(
                    e,
                    "Cannot extract entry token/commit number from '{name}', ignoring."
                );
            }
        }
    }

    let next = m + 1;
    if !entry_commit_valid(next) {
        return Err(log_error_synthetic!(
            Errno::E2BIG,
            "Too many commits already in place, refusing."
        ));
    }
    log_debug!("Picking commit {next} for new commit.");
    c.entry_commit = next;
    Ok(())
}

/// Removes what is left of attempts that did not get to the end: space is scarce here.
fn clean_temporary_files(fd: BorrowedFd<'_>) -> Result {
    let dfd = fd_reopen(fd, OFlag::O_CLOEXEC | OFlag::O_DIRECTORY)
        .map_err(|e| log_error_errno!(e, "Failed to open directory"))?;
    let entries = readdir_all(dfd.as_fd(), RecurseDirFlags::ENSURE_TYPE)
        .map_err(|e| log_error_errno!(e, "Failed to enumerate contents of directory"))?;
    for e in entries {
        if e.kind != libc::DT_REG || !e.name.to_bytes().starts_with(b".#") {
            continue;
        }
        match unlinkat(&dfd, e.name.as_c_str(), UnlinkatFlags::NoRemoveDir) {
            Ok(()) | Err(Errno::ENOENT) => {}
            Err(error) => {
                log_warning_errno!(
                    error,
                    "Failed to remove temporary file '{}', ignoring",
                    e.name.to_string_lossy()
                );
            }
        }
    }
    Ok(())
}

fn link_context_unlink_oldest(c: &LinkContext, dollar_boot: &DollarBoot) -> Result {
    let path = Some(dollar_boot.path.as_str());
    let (esp, xbootldr) = match dollar_boot.source {
        BootEntrySource::Esp => (path, None),
        BootEntrySource::Xbootldr => (None, path),
    };
    let mut config = boot_config_load_and_select(c.root.path.as_deref(), (esp, 0), (xbootldr, 0))?;

    let ids = boot_config_find_oldest_commit(&config, c.token()).map_err(|e| match e {
        Errno::ENXIO => log_error_errno_field!(e, "No suitable boot menu entry to delete found."),
        Errno::EBUSY => {
            log_error_errno_field!(e, "Refusing to remove currently booted boot menu entry.")
        }
        e => log_error_errno!(e, "Failed to find suitable oldest boot menu entry"),
    })?;
    let mut known_files = boot_config_count_known_files(&config, dollar_boot.source);
    let mut ret = Ok(());
    for id in &ids {
        if let Some(entry) = boot_config_find_entry(&mut config, id) {
            let r = boot_entry_unlink(
                entry,
                &dollar_boot.path,
                dollar_boot.fd.as_fd(),
                &mut known_files,
                false,
            );
            gather(&mut ret, r);
        }
    }
    ret
}

fn verify_keep_free(c: &LinkContext, dollar_boot: &DollarBoot) -> Result {
    if c.keep_free == 0 {
        return Ok(());
    }
    let f = vfs_free_bytes(dollar_boot.fd.as_fd())
        .map_err(|e| log_error_errno!(e, "Failed to statvfs() the $BOOT partition"))?;
    if f < c.keep_free {
        return Err(log_error_synthetic!(
            Errno::EDQUOT,
            "Not installing boot menu entry, free space after installation of {} would be below configured keep \
             free size {}.",
            format_bytes(f),
            format_bytes(c.keep_free)
        ));
    }
    Ok(())
}

fn pin_directory(dollar_boot: &DollarBoot, path: &str, j: &str) -> Result<OwnedFd> {
    let flags =
        ChaseFlags::PROHIBIT_SYMLINKS | ChaseFlags::MKDIR_0755 | ChaseFlags::MUST_BE_DIRECTORY;
    let fd = dollar_boot.fd.as_fd();
    chaseat(fd, fd, path, flags)
        .and_then(|c| c.fd.ok_or(Errno::EBADF))
        .map_err(|e| log_error_errno!(e, "Failed to pin '/{path}' directory below '{j}'"))
}

/// Everything is written before the first file gets its name, so that there are no entries that lack something.
fn run_link_now(c: &mut LinkContext, kernel: &Kernel, dollar_boot: &DollarBoot) -> Result {
    let j = path_join(&[c.root.path.as_deref().unwrap_or("/"), &dollar_boot.path]);
    let loader_entries_dir_fd = pin_directory(dollar_boot, "loader/entries", &j)?;
    let _ = clean_temporary_files(loader_entries_dir_fd.as_fd());
    link_context_pick_entry_commit(c, loader_entries_dir_fd.as_fd())?;
    log_info!("Will create commit {}.", c.entry_commit);

    let entry_token_dir_fd = pin_directory(dollar_boot, c.token(), &j)?;
    let _ = clean_temporary_files(entry_token_dir_fd.as_fd());

    // How much is free is only known when everything has been written.
    let _ = syncfs(&dollar_boot.fd);
    verify_keep_free(c, dollar_boot)?;

    let mut profiles = Vec::new();
    for p in 0..UNIFIED_PROFILES_MAX {
        let Some(texts) = pe_find_uki_sections(kernel.fd.as_fd(), &j, p)? else {
            break;
        };
        profiles.push(begin_write_entry_file(
            c,
            &dollar_boot.path,
            &kernel.filename,
            p,
            &texts,
            loader_entries_dir_fd.as_fd(),
        )?);
    }
    if profiles.is_empty() {
        return Err(log_error_synthetic!(
            Errno::EBADMSG,
            "UKI with no valid profile, refusing."
        ));
    }

    let contents = Contents::File(
        kernel
            .fd
            .try_clone()
            .map_err(|e| Errno::from_raw(e.raw_os_error().unwrap_or(libc::EIO)))?,
    );
    let kernel_temp = begin_copy_file(&contents, &kernel.filename, entry_token_dir_fd.as_fd())?;
    let extra_temps = c
        .extra
        .iter()
        .map(|x| begin_copy_file(&x.contents, &x.filename, entry_token_dir_fd.as_fd()))
        .collect::<Result<Vec<_>>>()?;

    let _ = syncfs(&dollar_boot.fd);
    verify_keep_free(c, dollar_boot)?;

    finalize_file(&kernel.filename, kernel_temp)?;
    for (x, t) in c.extra.iter().zip(extra_temps) {
        finalize_file(&x.filename, t)?;
    }
    for (filename, t) in profiles {
        finalize_file(&filename, Some(t))?;
        let id = boot_filename_extract_tries(&filename).map_err(|e| {
            log_full_errno_field!(
                LOG_WARNING,
                e,
                "Failed to extract tries counters from id '{filename}'"
            )
        })?;
        c.linked_ids.push(id.stripped);
    }

    let _ = syncfs(&dollar_boot.fd);
    Ok(())
}

/// Removes old commits until there is enough space.
fn run_link(c: &mut LinkContext, kernel: &Kernel, dollar_boot: &DollarBoot) -> Result {
    link_context_pick_entry_token(c)?;

    let mut n_removals = 0;
    while let Err(e) = run_link_now(c, kernel, dollar_boot) {
        if !errno_is_disk_space(e) {
            return Err(e);
        }
        log_notice!(
            "Attempt to link entry failed due to exhausted disk space, trying to remove oldest boot menu entry."
        );
        if link_context_unlink_oldest(c, dollar_boot).is_err() {
            log_warning!(
                "Attempted to make space on $BOOT, but this failed, attempt to link entry failed."
            );
            return Err(e);
        }
        log_info!(
            "Removing oldest boot menu entry succeeded, will retry to create boot loader menu entry."
        );
        n_removals += 1;
    }

    let j = c.linked_ids.join("', '");
    if n_removals > 0 {
        log_info!(
            "Successfully installed boot loader entries '{j}', after removing {n_removals} old entries."
        );
    } else {
        log_info!("Successfully installed boot loader entries '{j}'.");
    }
    Ok(())
}

pub fn verb_link(argv: &[String], _: usize, args: &mut Args) -> Result<i32> {
    let x = parse_path_argument(&argv[1], false)?.unwrap_or_default();
    let mut c = LinkContext::from_cmdline_common(args)?;
    let kernel = kernel_from_cmdline(&x)?;
    link_context_add_cmdline_extras(args, &mut c)?;
    let dollar_boot = link_context_acquire_dollar_boot(args, &c.root)?;
    run_link(&mut c, &kernel, &dollar_boot).map(|()| 0)
}

/// Where staged kernels are, those of the administrator first.
const UKI_AUTO_DIRS: &[&str] = &[
    "etc/systemd/uki",
    "run/systemd/uki",
    "var/lib/systemd/uki",
    "usr/local/lib/systemd/uki",
    "usr/lib/systemd/uki",
];

const AUTO_LINK_EXTRA_SUFFIXES: &[&str] = &[".sysext.raw", ".confext.raw", ".cred"];

fn regular_filter(suffix: &str) -> PickFilter<'_> {
    PickFilter {
        type_mask: 1 << libc::DT_REG,
        basename: None,
        version: None,
        architecture: None,
        suffix: Some(suffix),
    }
}

fn link_context_add_extra(
    c: &mut LinkContext,
    dir_fd: BorrowedFd<'_>,
    path: &str,
    filename: &str,
) -> Result {
    if !efi_loader_entry_resource_filename_valid(filename) {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Extra file '{filename}' is not suitable for reference in a boot menu entry, refusing."
        ));
    }
    let fd = open_regular(dir_fd, path, OFlag::empty())
        .map_err(|e| log_error_errno!(e, "Failed to open extra file '{path}'"))?;
    c.extra.push(ExtraFile {
        filename: filename.to_owned(),
        contents: Contents::File(fd),
    });
    Ok(())
}

/// Takes the files in `extras.d/`, with `foo.cred.v/` standing for the newest version in there. A name that was `seen` in
/// a directory with higher priority is skipped.
fn link_context_add_extras(
    c: &mut LinkContext,
    uki_dir_fd: BorrowedFd<'_>,
    seen: &mut BTreeSet<String>,
) -> Result {
    let flags = OFlag::O_DIRECTORY | OFlag::O_CLOEXEC;
    let dir = match chase_and_openat(
        c.root.fd(),
        uki_dir_fd,
        "extras.d",
        ChaseFlags::empty(),
        flags,
    ) {
        Err(Errno::ENOENT) => return Ok(()),
        r => r.map_err(|e| log_error_errno!(e, "Failed to open extras.d/ directory"))?,
    };
    let flags = RecurseDirFlags::IGNORE_DOT | RecurseDirFlags::ENSURE_TYPE | RecurseDirFlags::SORT;
    let des = readdir_all(dir.as_fd(), flags)
        .map_err(|e| log_error_errno!(e, "Failed to enumerate extras.d/ directory"))?;

    for de in des {
        let name = de.name.to_string_lossy();
        let (key, kind) = match name.strip_suffix(".v") {
            Some(key) => (key, libc::DT_DIR),
            None => (&*name, libc::DT_REG),
        };
        let Some(suffix) = AUTO_LINK_EXTRA_SUFFIXES
            .iter()
            .find(|suffix| key.ends_with(**suffix))
        else {
            continue;
        };
        if de.kind != kind || seen.contains(key) {
            continue;
        }

        if kind == libc::DT_DIR {
            let filters = [regular_filter(suffix)];
            let pick = match path_pick(
                None,
                c.root.fd(),
                dir.as_fd(),
                &name,
                &filters,
                PickFlags::empty(),
            ) {
                Err(Errno::ENOENT) | Ok(None) => {
                    log_debug!("No matching entry in versioned directory '{name}', skipping.");
                    continue;
                }
                Err(e) => return Err(log_error_errno!(e, "Failed to pick version in '{name}'")),
                Ok(Some(pick)) => pick,
            };
            let filename = path_extract_filename(&pick.path).map_err(|e| {
                log_error_errno!(e, "Failed to extract filename from '{}'", pick.path)
            })?;
            link_context_add_extra(c, dir.as_fd(), &pick.path, &filename)?;
        } else {
            link_context_add_extra(c, dir.as_fd(), &name, &name)?;
        }
        seen.insert(key.to_owned());
    }
    Ok(())
}

fn link_context_find_kernel(c: &LinkContext, uki_dir_fd: BorrowedFd<'_>) -> Result<Option<Kernel>> {
    const NAME: &str = "kernel.efi";
    let (filename, fd) = match open_regular(uki_dir_fd, NAME, OFlag::O_NOFOLLOW) {
        Ok(fd) => (NAME.to_owned(), fd),
        Err(Errno::ENOENT) => {
            let filters = [regular_filter(".efi")];
            let r = path_pick(
                None,
                c.root.fd(),
                uki_dir_fd,
                "kernel.efi.v",
                &filters,
                PickFlags::empty(),
            );
            let pick = match r {
                Err(Errno::ENOENT) | Ok(None) => return Ok(None),
                Err(e) => {
                    return Err(log_error_errno!(
                        e,
                        "Failed to pick UKI version in 'kernel.efi.v'"
                    ));
                }
                Ok(Some(pick)) => pick,
            };
            let path = pick.path;
            let filename = path_extract_filename(&path)
                .map_err(|e| log_error_errno!(e, "Failed to extract filename from '{path}'"))?;
            let fd = fd_reopen(pick.fd.as_fd(), REGULAR_FLAGS)
                .map_err(|e| log_error_errno!(e, "Failed to open UKI '{path}'"))?;
            fd_verify_regular(fd.as_fd())
                .map_err(|e| log_error_errno!(e, "UKI '{path}' is not a regular file"))?;
            (filename, fd)
        }
        Err(e) => return Err(log_error_errno!(e, "Failed to open '{NAME}'")),
    };
    if !efi_loader_entry_resource_filename_valid(&filename) {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "UKI '{filename}' is not suitable for reference in a boot menu entry."
        ));
    }
    validate_kernel(fd.as_fd(), &filename)?;
    Ok(Some(Kernel { filename, fd }))
}

/// Finds a staged kernel and extra resources, which may be in different directories.
fn link_context_discover_resources(c: &mut LinkContext) -> Result<Option<Kernel>> {
    let mut seen = BTreeSet::new();
    let mut kernel = None;
    for dir in UKI_AUTO_DIRS {
        let flags = OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC;
        let fd = c.root.fd();
        let uki_dir_fd = match chase_and_openat(fd, fd, dir, ChaseFlags::MUST_BE_DIRECTORY, flags) {
            Err(Errno::ENOENT) => continue,
            r => r.map_err(|e| log_error_errno!(e, "Failed to open '{dir}'"))?,
        };
        if kernel.is_none() {
            kernel = link_context_find_kernel(c, uki_dir_fd.as_fd())?;
        }
        link_context_add_extras(c, uki_dir_fd.as_fd(), &mut seen)?;
    }
    if kernel.is_none() {
        log_debug!("No UKI found in any of the search directories, nothing to link.");
    }
    Ok(kernel)
}

pub fn verb_link_auto(_: &[String], _: usize, args: &mut Args) -> Result<i32> {
    let mut c = LinkContext::from_cmdline_common(args)?;
    let Some(kernel) = link_context_discover_resources(&mut c)? else {
        log_info!("No UKI staged for linking, nothing to do.");
        return Ok(0);
    };
    link_context_add_cmdline_extras(args, &mut c)?;
    let dollar_boot = link_context_acquire_dollar_boot(args, &c.root)?;
    run_link(&mut c, &kernel, &dollar_boot).map(|()| 0)
}

struct LinkParameters {
    root: RootParameter,
    esp_path: Option<String>,
    xbootldr_path: Option<String>,
    entry_token_type: Option<BootEntryTokenType>,
    entry_title: Option<String>,
    entry_version: Option<String>,
    entry_commit: u64,
    kernel_filename: Option<String>,
    kernel_fd_index: u32,
    extra_files: Value,
    tries_left: u32,
    keep_free: u64,
}

impl Default for LinkParameters {
    fn default() -> Self {
        Self {
            root: RootParameter::default(),
            esp_path: None,
            xbootldr_path: None,
            entry_token_type: None,
            entry_title: None,
            entry_version: None,
            entry_commit: 0,
            kernel_filename: None,
            kernel_fd_index: u32::MAX,
            extra_files: Value::NULL,
            tries_left: u32::MAX,
            keep_free: u64::MAX,
        }
    }
}

static LINK_DISPATCH_TABLE: &[DispatchField<LinkParameters>] = sd_varlink::dispatch_table! {
    LinkParameters;
    "rootFileDescriptor",   _,                    json::dispatch_uint32,          root.fd_index,    0;
    "rootDirectory",        VariantType::String,  json::dispatch_path,            root.path,        0;
    "espPath",              VariantType::String,  json::dispatch_path,            esp_path,         0;
    "xbootldrPath",         VariantType::String,  json::dispatch_path,            xbootldr_path,    0;
    "bootEntryTokenType",   VariantType::String,  dispatch_boot_entry_token_type, entry_token_type, 0;
    "entryTitle",           VariantType::String,  json::dispatch_string,          entry_title,      0;
    "entryVersion",         VariantType::String,  json::dispatch_string,          entry_version,    0;
    "entryCommit",          VariantType::Integer, json::dispatch_uint64,          entry_commit,     0;
    "kernelFilename",       VariantType::String,  dispatch_resource_filename,     kernel_filename,  json::MANDATORY;
    "kernelFileDescriptor", _,                    json::dispatch_uint32,          kernel_fd_index,  json::MANDATORY;
    "extraFiles",           VariantType::Array,   json::dispatch_variant,         extra_files,      0;
    "triesLeft",            _,                    json::dispatch_uint32,          tries_left,       0;
    "keepFree",             _,                    json::dispatch_uint64,          keep_free,        0;
};

static LINK_AUTO_DISPATCH_TABLE: &[DispatchField<LinkParameters>] = sd_varlink::dispatch_table! {
    LinkParameters;
    "rootFileDescriptor",   _,                    json::dispatch_uint32,          root.fd_index,    0;
    "rootDirectory",        VariantType::String,  json::dispatch_path,            root.path,        0;
    "espPath",              VariantType::String,  json::dispatch_path,            esp_path,         0;
    "xbootldrPath",         VariantType::String,  json::dispatch_path,            xbootldr_path,    0;
    "bootEntryTokenType",   VariantType::String,  dispatch_boot_entry_token_type, entry_token_type, 0;
    "entryTitle",           VariantType::String,  json::dispatch_string,          entry_title,      0;
    "entryVersion",         VariantType::String,  json::dispatch_string,          entry_version,    0;
    "entryCommit",          VariantType::Integer, json::dispatch_uint64,          entry_commit,     0;
    "triesLeft",            _,                    json::dispatch_uint32,          tries_left,       0;
    "keepFree",             _,                    json::dispatch_uint64,          keep_free,        0;
};

fn dispatch_resource_filename(
    name: &str,
    v: &Value,
    flags: DispatchFlags,
    target: &mut Option<String>,
) -> Result {
    json::dispatch_filename(name, v, flags, target)?;
    match target {
        Some(filename) if !efi_loader_entry_resource_filename_valid(filename) => {
            let what = "a valid boot entry resource filename";
            json::json_log!(v, flags, "JSON field '{name}' is not {what}.");
            Err(Errno::EINVAL)
        }
        _ => Ok(()),
    }
}

struct ExtraParameters {
    filename: Option<String>,
    fd_index: u32,
    data: Vec<u8>,
}

static EXTRA_DISPATCH_TABLE: &[DispatchField<ExtraParameters>] = sd_varlink::dispatch_table! {
    ExtraParameters;
    "filename",       VariantType::String, dispatch_resource_filename, filename, json::MANDATORY;
    "fileDescriptor", _,                   json::dispatch_uint32,      fd_index, 0;
    "data",           VariantType::String, json::dispatch_unbase64,    data,     0;
};

/// Every file comes either as a descriptor or as data.
fn dispatch_extras(link: &Link<()>, extra_files: &Value) -> Result<Vec<ExtraFile>> {
    const NAME: &str = "extraFiles";
    let invalid = || {
        link.error_invalid_parameter_name(NAME)
            .and(Err(Errno::EINVAL))
    };
    let mut extra = Vec::new();
    for i in extra_files.as_array().into_iter().flatten() {
        let mut xp = ExtraParameters {
            filename: None,
            fd_index: u32::MAX,
            data: Vec::new(),
        };
        if json::dispatch(i, EXTRA_DISPATCH_TABLE, DispatchFlags::empty(), &mut xp).is_err() {
            return invalid();
        }
        let have_data = i.get("data").is_some_and(Value::is_string);
        if have_data == (xp.fd_index != u32::MAX) {
            return invalid();
        }
        let contents = if have_data {
            Contents::Data(xp.data)
        } else {
            let fd = link
                .peek_dup_fd(xp.fd_index as usize)
                .map_err(|e| log_debug_errno!(e, "Failed to acquire extra fd from Varlink"))?;
            if fd_verify_safe_flags(fd.as_fd()).is_err() {
                return invalid();
            }
            fd_verify_regular(fd.as_fd()).map_err(|e| {
                log_debug_errno!(
                    e,
                    "Failed to validate that the extra file is a regular file descriptor"
                )
            })?;
            Contents::File(fd)
        };
        extra.push(ExtraFile {
            filename: xp.filename.unwrap_or_default(),
            contents,
        });
    }
    Ok(extra)
}

fn vl_link_prepare(
    link: &Link<()>,
    p: &mut LinkParameters,
    extra: Vec<ExtraFile>,
) -> Result<LinkContext> {
    let root = p.root.open(link)?;
    let invalid = |name| {
        link.error_invalid_parameter_name(name)
            .and(Err(Errno::EINVAL))
    };
    if p.entry_title
        .as_deref()
        .is_some_and(|t| !efi_loader_entry_title_valid(t))
    {
        return invalid("entryTitle");
    }
    if p.entry_version
        .as_deref()
        .is_some_and(|v| !version_is_valid(v, VersionFlags::empty()))
    {
        return invalid("entryVersion");
    }
    if p.entry_commit != 0 && !entry_commit_valid(p.entry_commit) {
        return invalid("entryCommit");
    }
    let kind = p.entry_token_type.unwrap_or(BootEntryTokenType::Auto);
    Ok(LinkContext {
        root,
        machine_id: Id128::NULL,
        entry_token: BootEntryToken { kind, token: None },
        entry_title: p.entry_title.take(),
        entry_version: p.entry_version.take(),
        entry_commit: p.entry_commit,
        extra,
        tries_left: Some(p.tries_left).filter(|t| *t != u32::MAX),
        keep_free: if p.keep_free == u64::MAX {
            KEEP_FREE_BYTES_DEFAULT
        } else {
            p.keep_free
        },
        linked_ids: Vec::new(),
    })
}

fn vl_link_finish(
    link: &Link<()>,
    p: &LinkParameters,
    c: &mut LinkContext,
    kernel: &Kernel,
    with_ids: bool,
) -> Result {
    let from = |source, p: BootPartition| DollarBoot {
        source,
        path: p.path,
        fd: p.fd,
    };
    let rfd = c.root.fd();
    let dollar_boot = match find_xbootldr_and_warn_at(rfd, p.xbootldr_path.as_deref(), Some(false))
    {
        Ok(b) => from(BootEntrySource::Xbootldr, b),
        Err(Errno::ENOKEY) => match find_esp_and_warn_at(rfd, p.esp_path.as_deref(), Some(false)) {
            Err(Errno::ENOKEY) => {
                return link.error("io.systemd.BootControl.NoDollarBootFound", Value::NULL);
            }
            r => from(BootEntrySource::Esp, r?),
        },
        Err(e) => return Err(e),
    };

    match run_link(c, kernel, &dollar_boot) {
        Err(Errno::EUNATCH) => {
            return link.error(
                "io.systemd.BootControl.BootEntryTokenUnavailable",
                Value::NULL,
            );
        }
        r => r?,
    }
    if with_ids {
        link.reply(Builder::new().strv("ids", &c.linked_ids).build())
    } else {
        link.reply(Value::NULL)
    }
}

pub fn vl_method_link(_: &mut Args, link: &Link<()>, parameters: &Value, _: MethodFlags) -> Result {
    let mut p = LinkParameters::default();
    link.dispatch(parameters, LINK_DISPATCH_TABLE, &mut p)?;
    let extra = dispatch_extras(link, &p.extra_files)?;
    varlink_check_privileged_peer(link)?;
    let mut c = vl_link_prepare(link, &mut p, extra)?;

    let fd = link
        .peek_dup_fd(p.kernel_fd_index as usize)
        .map_err(|e| log_debug_errno!(e, "Failed to acquire kernel fd from Varlink"))?;
    if fd_verify_safe_flags(fd.as_fd()).is_err() {
        return link.error_invalid_parameter_name("kernelFileDescriptor");
    }
    fd_verify_regular(fd.as_fd()).map_err(|e| {
        log_debug_errno!(
            e,
            "Failed to validate that kernel image file is a regular file descriptor"
        )
    })?;
    match inspect_kernel(fd.as_fd(), "") {
        Err(e) if e != Errno::EBADMSG => return Err(e),
        Ok(k) if k.kind == KernelImageType::Uki => {}
        _ => return link.error("io.systemd.BootControl.InvalidKernelImage", Value::NULL),
    }
    let kernel = Kernel {
        filename: p.kernel_filename.clone().unwrap_or_default(),
        fd,
    };
    vl_link_finish(link, &p, &mut c, &kernel, true)
}

pub fn vl_method_link_auto(
    _: &mut Args,
    link: &Link<()>,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    let mut p = LinkParameters::default();
    link.dispatch(parameters, LINK_AUTO_DISPATCH_TABLE, &mut p)?;
    varlink_check_privileged_peer(link)?;
    let mut c = vl_link_prepare(link, &mut p, Vec::new())?;
    let Some(kernel) = link_context_discover_resources(&mut c)? else {
        return link.reply(Builder::new().strv("ids", &[] as &[&str]).build());
    };
    vl_link_finish(link, &p, &mut c, &kernel, true)
}

/// systemd-sysupdate calls this when it has downloaded something, which may be a new kernel.
pub fn vl_method_on_completed_update(
    _: &mut Args,
    link: &Link<()>,
    _: &Value,
    _: MethodFlags,
) -> Result {
    varlink_check_privileged_peer(link)?;
    let mut p = LinkParameters::default();
    let mut c = vl_link_prepare(link, &mut p, Vec::new())?;
    let Some(kernel) = link_context_discover_resources(&mut c)? else {
        return link.reply(Value::NULL);
    };
    vl_link_finish(link, &p, &mut c, &kernel, false)
}
