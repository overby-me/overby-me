//! `src/core/exec-credential.c`: LoadCredential=, SetCredential= and
//! ImportCredential=.

use std::os::fd::{AsFd, BorrowedFd, OwnedFd};

use nix::fcntl::{OFlag, open, openat};
use nix::mount::{MntFlags, umount2};
use nix::sched::{CloneFlags, setns, unshare};
use nix::sys::stat::{Mode, fchmod};
use nix::unistd::getuid;
use sd_basic::acl_util::{
    AclPerm, fd_acl_make_read_only, fd_acl_make_writable, fd_add_uid_acl_permission,
};
use sd_basic::creds_util::{
    CREDENTIAL_ENCRYPTED_SIZE_MAX, CREDENTIAL_SIZE_MAX, CREDENTIALS_TOTAL_SIZE_MAX,
    CredentialFlags, credential_name_valid, decrypt_credential_and_warn, ipc_decrypt_credential,
};
use sd_basic::errno::{errno_is_not_supported, errno_is_privilege};
use sd_basic::fd_util::{AT_FDCWD, fd_reopen};
use sd_basic::fileio::{ReadFullFileFlags, read_full_file_full};
use sd_basic::fs_util::{access_nofollow_at, open_mkdir};
use sd_basic::glob_util::safe_glob;
use sd_basic::io_util::{loop_read, loop_write};
use sd_basic::label_util::{LabelFixFlags, label_fix_full};
use sd_basic::log::{LOG_DEBUG, LOG_ERR, LOG_INFO, LOG_WARNING, log_enabled};
use sd_basic::missing_syscall::{
    FSCONFIG_CMD_RECONFIGURE, MOVE_MOUNT_BENEATH, MOVE_MOUNT_F_EMPTY_PATH, OPEN_TREE_CLOEXEC,
    OPEN_TREE_CLONE, fsconfig_cmd, fsconfig_set, move_mount, open_tree,
};
use sd_basic::mkdir::mkdir_label;
use sd_basic::mount_util::{fsmount_credentials_fs, mount_exchange_graceful, umount_verbose};
use sd_basic::mountpoint_util::path_is_mount_point;
use sd_basic::namespace_util::{
    NamespaceEnterFlags, NamespaceFds, NamespaceSelection, NamespaceType, is_our_namespace,
    pidref_namespace_open,
};
use sd_basic::path_lookup::{credential_store_path, credential_store_path_encrypted};
use sd_basic::path_util::{
    filename_is_valid, path_extract_filename, path_is_absolute, path_is_valid, path_join,
    path_startswith,
};
use sd_basic::pidref::pidref_is_set;
use sd_basic::process_util::{
    ForkFlags, ForkResult, WaitFlags, namespace_fork_full, pidref_wait_for_terminate_and_check,
    read_errno, report_errno_and_exit,
};
use sd_basic::random_util::random_u64;
use sd_basic::recurse_dir::{
    RecurseDirEvent, RecurseDirFlags, RecurseDirItem, RecurseDirResult, recurse_dir,
};
use sd_basic::rm_rf::{RemoveFlags, rm_rf};
use sd_basic::runtime_scope::RuntimeScope;
use sd_basic::socket_util::{receive_one_fd, send_one_fd, socketpair};
use sd_basic::stat_util::dir_is_empty;
use sd_basic::time::now;
use sd_basic::unit_def::ExecDirectoryType;
use sd_basic::user_util::uid_is_valid;
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_error_errno, log_full_errno,
    log_full_errno_field, log_warning, log_warning_errno,
};

use crate::cgroup::{CGroupContext, cgroup_context_has_device_policy};
use crate::execute::{ExecContext, ExecFlags, ExecParameters};
use crate::manager::Manager;
use crate::unit::{UnitIdx, unit_main_pid};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExecLoadCredential {
    pub id: String,
    pub path: String,
    pub encrypted: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExecSetCredential {
    pub id: String,
    pub encrypted: bool,
    pub data: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ExecImportCredential {
    pub glob: String,
    /// Replaces the part of the name in front of the wildcard.
    pub rename: Option<String>,
}

/// Replaces an earlier one of the same name, in place.
pub fn exec_context_put_load_credential(
    c: &mut ExecContext,
    id: &str,
    path: &str,
    encrypted: bool,
) -> Result {
    c.load_credentials.insert(
        id.into(),
        ExecLoadCredential {
            id: id.into(),
            path: path.into(),
            encrypted,
        },
    );
    Ok(())
}

/// Replaces an earlier one of the same name, in place.
pub fn exec_context_put_set_credential(
    c: &mut ExecContext,
    id: &str,
    data: Vec<u8>,
    encrypted: bool,
) -> Result {
    c.set_credentials.insert(
        id.into(),
        ExecSetCredential {
            id: id.into(),
            encrypted,
            data,
        },
    );
    Ok(())
}

pub fn exec_context_put_import_credential(
    c: &mut ExecContext,
    glob: &str,
    rename: Option<&str>,
) -> Result {
    let rename = rename.filter(|r| !r.is_empty()).map(Into::into);
    c.import_credentials.insert(ExecImportCredential {
        glob: glob.into(),
        rename,
    });
    Ok(())
}

pub fn exec_params_need_credentials(p: &ExecParameters) -> bool {
    p.flags
        .intersects(ExecFlags::SETUP_CREDENTIALS | ExecFlags::SETUP_CREDENTIALS_FRESH)
}

pub fn exec_context_has_credentials(c: &ExecContext) -> bool {
    !c.set_credentials.is_empty()
        || !c.load_credentials.is_empty()
        || !c.import_credentials.is_empty()
}

pub fn mount_point_is_credentials(runtime_prefix: &str, path: &str) -> bool {
    path_startswith(path, runtime_prefix)
        .is_some_and(|e| path_startswith(e, "credentials").is_some())
}

fn get_credential_directory(runtime_prefix: Option<&str>, unit: &str) -> Option<String> {
    runtime_prefix.map(|prefix| path_join(&[prefix, "credentials", unit]))
}

/// `None` if there are no credentials.
pub fn exec_context_get_credential_directory(
    c: &ExecContext,
    p: &ExecParameters,
    unit: &str,
) -> Result<Option<String>> {
    if !exec_params_need_credentials(p) || !exec_context_has_credentials(c) {
        return Ok(None);
    }
    Ok(get_credential_directory(
        p.prefix[ExecDirectoryType::Runtime as usize].as_deref(),
        unit,
    ))
}

pub fn exec_context_destroy_credentials(
    _c: &ExecContext,
    runtime_prefix: Option<&str>,
    unit: &str,
) -> Result {
    if let Some(p) = get_credential_directory(runtime_prefix, unit) {
        // Either a file system of its own or a plain directory.
        let _ = umount2(p.as_str(), MntFlags::MNT_DETACH | MntFlags::UMOUNT_NOFOLLOW);
        let _ = rm_rf(&p, RemoveFlags::ROOT | RemoveFlags::CHMOD);
    }
    Ok(())
}

struct SetupCredentialsContext<'a> {
    scope: RuntimeScope,
    exec_context: &'a ExecContext,
    unit: &'a str,
    runtime_prefix: &'a str,
    received_credentials_directory: Option<&'a str>,
    received_encrypted_credentials_directory: Option<&'a str>,
    always_ipc: bool,
    uid: u32,
    gid: u32,
}

struct LoadCredentialArguments<'a> {
    context: &'a SetupCredentialsContext<'a>,
    encrypted: bool,
    write_dfd: BorrowedFd<'a>,
    ownership_ok: bool,
    /// The bytes that may still be written.
    left: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CredentialSearchPath {
    Trusted,
    Encrypted,
    All,
}

/// Overwrites the contents when dropped.
struct Secret(Vec<u8>);

impl Drop for Secret {
    fn drop(&mut self) {
        // SAFETY: the memory belongs to the vector.
        unsafe { libc::explicit_bzero(self.0.as_mut_ptr().cast(), self.0.len()) };
    }
}

/// What we received ourselves, followed by /etc/credstore/ or /etc/credstore.encrypted/ and their
/// counterparts in /run/ and /usr/lib/.
fn credential_search_path(
    context: &SetupCredentialsContext<'_>,
    path: CredentialSearchPath,
) -> Result<Vec<String>> {
    let mut l: Vec<String> = Vec::new();
    if path != CredentialSearchPath::Trusted {
        l.extend(
            context
                .received_encrypted_credentials_directory
                .map(Into::into),
        );
        l.append(&mut credential_store_path_encrypted(context.scope)?);
    }
    if path != CredentialSearchPath::Encrypted {
        l.extend(context.received_credentials_directory.map(Into::into));
        l.append(&mut credential_store_path(context.scope)?);
    }
    if log_enabled(LOG_DEBUG) {
        log_debug!("Credential search path is: {}", l.join(":"));
    }
    Ok(l)
}

fn write_credential(
    dfd: BorrowedFd<'_>,
    id: &str,
    data: &[u8],
    uid: u32,
    gid: u32,
    ownership_ok: bool,
) -> Result {
    let flags = OFlag::O_CREAT | OFlag::O_EXCL | OFlag::O_WRONLY | OFlag::O_CLOEXEC;
    let fd = openat(dfd, id, flags, Mode::from_bits_truncate(0o600))?;
    loop_write(fd.as_fd(), data)?;
    fchmod(&fd, Mode::from_bits_truncate(0o400))?;

    if uid_is_valid(uid) && uid != getuid().as_raw() {
        match fd_add_uid_acl_permission(fd.as_fd(), uid, AclPerm::READ) {
            // An ACL says what we want: the user may read this and nothing else. An owner could give
            // himself more, unless the file system is mounted read-only afterwards.
            Err(e) if (errno_is_not_supported(e) || errno_is_privilege(e)) && ownership_ok => {
                nix::unistd::fchown(&fd, Some(uid.into()), Some(gid.into()))?;
            }
            r => r?,
        }
    }
    Ok(())
}

/// With `graceful` a credential that cannot be decrypted is skipped.
fn maybe_decrypt_and_write_credential(
    args: &mut LoadCredentialArguments<'_>,
    id: &str,
    data: &[u8],
    graceful: bool,
) -> Result {
    let context = args.context;
    let plaintext;
    let mut data = data;
    if args.encrypted {
        let timestamp = now(libc::CLOCK_REALTIME);
        let uid = getuid().as_raw();
        let r = if context.scope == RuntimeScope::System && !context.always_ipc {
            decrypt_credential_and_warn(Some(id), timestamp, uid, data, CredentialFlags::ANY_SCOPE)
        } else {
            // A user manager has no access to the secret of the machine and most likely none to the
            // TPM, and a device sandbox might block the latter for us. A service does it then.
            let flags = match context.scope {
                RuntimeScope::System => CredentialFlags::ANY_SCOPE,
                _ => CredentialFlags::empty(),
            };
            ipc_decrypt_credential(Some(id), timestamp, uid, data, flags)
        };
        match r {
            Ok(p) => plaintext = Secret(p),
            Err(e) if graceful => {
                log_warning_errno!(e, "Unable to decrypt credential '{id}', skipping");
                return Ok(());
            }
            Err(e) => return Err(e),
        }
        data = &plaintext.0;
    }

    let add = id.len() + data.len();
    if add > args.left {
        return Err(Errno::E2BIG);
    }
    write_credential(
        args.write_dfd,
        id,
        data,
        context.uid,
        context.gid,
        args.ownership_ok,
    )
    .map_err(|e| log_debug_errno!(e, "Failed to write credential '{id}'"))?;
    args.left -= add;
    Ok(())
}

/// Whether there is a credential of that name already, which then takes precedence.
fn credential_exists(dfd: BorrowedFd<'_>, id: &str) -> Result<bool> {
    match access_nofollow_at(dfd, id, libc::F_OK) {
        Ok(()) => Ok(true),
        Err(Errno::ENOENT) => Ok(false),
        Err(e) => Err(log_debug_errno!(
            e,
            "Failed to test if credential {id} exists"
        )),
    }
}

fn credential_size_max(encrypted: bool) -> usize {
    if encrypted {
        CREDENTIAL_ENCRYPTED_SIZE_MAX
    } else {
        CREDENTIAL_SIZE_MAX
    }
}

fn load_credential_glob(
    args: &mut LoadCredentialArguments<'_>,
    ic: &ExecImportCredential,
    search_path: &[String],
    flags: ReadFullFileFlags,
) -> Result {
    for d in search_path {
        let paths = match safe_glob(&path_join(&[d, &ic.glob]), 0) {
            Err(Errno::ENOENT) => continue,
            r => r?,
        };
        for p in &paths {
            let mut name = path_extract_filename(p)
                .map_err(|e| log_debug_errno!(e, "Failed to extract filename from '{p}'"))?;
            if let Some(rename) = &ic.rename {
                let literal = ic.glob.len() - usize::from(ic.glob.ends_with('*'));
                name = format!("{rename}{}", name.get(literal..).unwrap_or_default());
            }
            if !credential_name_valid(&name) {
                log_debug!("Skipping credential with invalid name: {name}");
                continue;
            }
            if credential_exists(args.write_dfd, &name)? {
                log_debug!("Skipping credential with duplicated ID {name} at {p}");
                continue;
            }

            let size = Some(credential_size_max(args.encrypted));
            let data = read_full_file_full(AT_FDCWD, p, None, size, flags, None)
                .map(Secret)
                .map_err(|e| log_debug_errno!(e, "Failed to read credential '{p}'"))?;
            maybe_decrypt_and_write_credential(args, &name, &data.0, true)?;
        }
    }
    Ok(())
}

/// `path` is one of these:
///
/// - with `read_dfd` the name of an entry in there, which may have vanished in the meantime.
/// - an absolute path, which may refer to a socket to read the credential from.
/// - the name of a credential that we received ourselves or that is in a credential store.
fn load_credential(
    args: &mut LoadCredentialArguments<'_>,
    id: &str,
    read_dfd: Option<BorrowedFd<'_>>,
    path: &str,
    connect_socket: bool,
) -> Result {
    let mut flags = ReadFullFileFlags::SECURE | ReadFullFileFlags::FAIL_WHEN_LARGER;
    let mut connect_socket = connect_socket;
    let mut search_path = None;
    let mut missing_ok = true;
    if read_dfd.is_some() {
        if !filename_is_valid(path) {
            return Err(Errno::EINVAL);
        }
    } else if path_is_absolute(path) {
        if !path_is_valid(path) {
            return Err(Errno::EINVAL);
        }
        connect_socket = true;
        missing_ok = false;
    } else if credential_name_valid(path) {
        search_path = Some(credential_search_path(
            args.context,
            CredentialSearchPath::All,
        )?);
    } else {
        return Err(Errno::EINVAL);
    }

    if args.encrypted {
        flags |= ReadFullFileFlags::UNBASE64;
    }
    let size = Some(credential_size_max(args.encrypted));

    // Tells the server which credential we want, and for which unit.
    let mut bindname = None;
    if connect_socket {
        flags |= ReadFullFileFlags::CONNECT_SOCKET;
        bindname = Some(format!(
            "@{:x}/unit/{}/{id}",
            random_u64(),
            args.context.unit
        ));
    }

    let r = match search_path {
        Some(search_path) => search_path
            .iter()
            .map(|d| read_full_file_full(AT_FDCWD, &path_join(&[d, path]), None, size, flags, None))
            .find(|r| !matches!(r, Err(Errno::ENOENT)))
            .unwrap_or(Err(Errno::ENOENT)),
        None => read_full_file_full(
            read_dfd.unwrap_or(AT_FDCWD),
            path,
            None,
            size,
            flags,
            bindname.as_deref(),
        ),
    };

    if let Err(e @ Errno::ENOENT) = r {
        // Not fatal if it was to be inherited: the service will get a clear error itself if it cannot
        // do without. Nor if there is a fallback in SetCredential=.
        let in_set_credentials = args.context.exec_context.set_credentials.contains_key(id);
        if missing_ok || in_set_credentials {
            let level = if in_set_credentials {
                LOG_DEBUG
            } else {
                LOG_INFO
            };
            log_full_errno!(
                level,
                e,
                "Couldn't read inherited credential '{path}', skipping"
            );
            return Ok(());
        }
    }
    let data = r
        .map(Secret)
        .map_err(|e| log_debug_errno!(e, "Failed to read credential '{path}'"))?;
    maybe_decrypt_and_write_credential(args, id, &data.0, false)
}

fn load_cred_recurse_dir_cb(
    args: &mut LoadCredentialArguments<'_>,
    event: RecurseDirEvent,
    item: &RecurseDirItem<'_>,
) -> Result<RecurseDirResult> {
    let (RecurseDirEvent::Entry, Some(path), Some(de)) = (event, item.path, item.de) else {
        return Ok(RecurseDirResult::Continue);
    };
    if !matches!(de.kind, libc::DT_REG | libc::DT_SOCK) {
        return Ok(RecurseDirResult::Continue);
    }

    let sub_id = path.replace('/', "_");
    if !credential_name_valid(&sub_id) {
        log_debug!("Credential would get ID '{sub_id}', which is not valid, refusing.");
        return Err(Errno::EINVAL);
    }
    if credential_exists(args.write_dfd, &sub_id)? {
        log_debug!("Skipping credential with duplicated ID {sub_id} at {path}");
        return Ok(RecurseDirResult::Continue);
    }
    let name = de.name.to_str().ok().ok_or(Errno::EINVAL)?;
    load_credential(args, &sub_id, item.dir_fd, name, de.kind == libc::DT_SOCK)?;
    Ok(RecurseDirResult::Continue)
}

/// Whether we might be unable to access the TPM, even as root, because /dev/ is a private one or
/// there is a list of device nodes that are allowed.
fn device_nodes_restricted(c: &ExecContext, cgroup_context: Option<&CGroupContext>) -> bool {
    c.private_devices || cgroup_context.is_some_and(cgroup_context_has_device_policy)
}

fn acquire_credentials(
    context: &SetupCredentialsContext<'_>,
    dfd: BorrowedFd<'_>,
    ownership_ok: bool,
) -> Result {
    let c = context.exec_context;
    let mut args = LoadCredentialArguments {
        context,
        encrypted: false,
        write_dfd: dfd,
        ownership_ok,
        left: CREDENTIALS_TOTAL_SIZE_MAX,
    };

    // The absolute path of a directory stands for everything in there.
    for lc in c.load_credentials.values() {
        args.encrypted = lc.encrypted;
        let mut sub_fd = None;
        if path_is_absolute(&lc.path) {
            match open(
                lc.path.as_str(),
                OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
                Mode::empty(),
            ) {
                Ok(fd) => sub_fd = Some(fd),
                Err(Errno::ENOTDIR | Errno::ENOENT) => {}
                Err(e) => {
                    return Err(log_debug_errno!(
                        e,
                        "Failed to open credential source '{}'",
                        lc.path
                    ));
                }
            }
        }
        match sub_fd {
            None => load_credential(&mut args, &lc.id, None, &lc.path, false)?,
            Some(sub_fd) => {
                recurse_dir(
                    sub_fd.as_fd(),
                    Some(&lc.id),
                    0,
                    None,
                    RecurseDirFlags::SORT
                        | RecurseDirFlags::IGNORE_DOT
                        | RecurseDirFlags::ENSURE_TYPE,
                    &mut |event, item| load_cred_recurse_dir_cb(&mut args, event, item),
                )?;
            }
        }
    }

    // These do not override any credentials found earlier.
    for ic in &c.import_credentials {
        let flags = ReadFullFileFlags::SECURE | ReadFullFileFlags::FAIL_WHEN_LARGER;
        let search_path = credential_search_path(context, CredentialSearchPath::Trusted)?;
        args.encrypted = false;
        load_credential_glob(&mut args, ic, &search_path, flags)?;

        let search_path = credential_search_path(context, CredentialSearchPath::Encrypted)?;
        args.encrypted = true;
        load_credential_glob(
            &mut args,
            ic,
            &search_path,
            flags | ReadFullFileFlags::UNBASE64,
        )?;
    }

    // Literal ones are defaults for all of the above.
    for sc in c.set_credentials.values() {
        args.encrypted = sc.encrypted;
        if credential_exists(dfd, &sc.id)? {
            log_debug!("Skipping credential with duplicated ID {}", sc.id);
            continue;
        }
        maybe_decrypt_and_write_credential(&mut args, &sc.id, &sc.data, false)?;
    }
    Ok(())
}

fn credentials_dir_finalize_permissions(
    dfd: BorrowedFd<'_>,
    uid: u32,
    gid: u32,
    ownership_ok: bool,
) -> Result {
    fd_acl_make_read_only(dfd)?;
    if uid_is_valid(uid) && uid != getuid().as_raw() {
        match fd_add_uid_acl_permission(dfd, uid, AclPerm::READ | AclPerm::EXECUTE) {
            Err(e) if (errno_is_not_supported(e) || errno_is_privilege(e)) && ownership_ok => {
                nix::unistd::fchown(dfd, Some(uid.into()), Some(gid.into()))?;
            }
            r => r?,
        }
    }
    Ok(())
}

/// Without the privileges to mount something. The credentials are prepared in a place that is
/// inaccessible, so that nobody sees half of them.
fn setup_credentials_plain_dir(context: &SetupCredentialsContext<'_>, cred_dir: &str) -> Result {
    let t = path_join(&[context.runtime_prefix, "systemd/temporary-credentials"]);
    match mkdir_label(&t, 0o700) {
        Err(e) if e != Errno::EEXIST => return Err(e),
        _ => {}
    }

    let workspace = path_join(&[&t, context.unit]);
    let dfd = open_mkdir(&workspace, OFlag::O_CLOEXEC | OFlag::O_EXCL, 0o700)
        .map_err(|e| log_debug_errno!(e, "Failed to create workspace for credentials"))?;

    let moved = fill_and_move_workspace(context, dfd.as_fd(), &workspace, cred_dir);
    if moved != Ok(Moved::Renamed) {
        let _ = rm_rf(
            &workspace,
            RemoveFlags::ROOT | RemoveFlags::MISSING_OK | RemoveFlags::CHMOD,
        );
    }
    moved?;

    // Last, since rename() requires that source and target are writable.
    credentials_dir_finalize_permissions(dfd.as_fd(), context.uid, context.gid, false)
        .map_err(|e| log_debug_errno!(e, "Failed to adjust ACLs of credentials dir"))
}

#[derive(PartialEq, Eq)]
enum Moved {
    Renamed,
    /// The workspace now is what was at the destination before.
    Exchanged,
}

fn fill_and_move_workspace(
    context: &SetupCredentialsContext<'_>,
    dfd: BorrowedFd<'_>,
    workspace: &str,
    cred_dir: &str,
) -> Result<Moved> {
    let _ = label_fix_full(dfd, None, Some(cred_dir), LabelFixFlags::empty(), None);
    acquire_credentials(context, dfd, false)?;

    match nix::fcntl::renameat(AT_FDCWD, workspace, AT_FDCWD, cred_dir) {
        Ok(()) => Ok(Moved::Renamed),
        Err(e @ (Errno::ENOTEMPTY | Errno::EEXIST)) => {
            let flags = OFlag::O_DIRECTORY | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW;
            let old_dfd = open(cred_dir, flags, Mode::empty())
                .map_err(|e| log_debug_errno!(e, "Failed to open credentials dir '{cred_dir}'"))?;
            let _ = fd_acl_make_writable(old_dfd.as_fd());

            log_full_errno_field!(
                LOG_DEBUG,
                e,
                "Credential dir '{cred_dir}' already populated, exchanging with workspace."
            );
            let flags = nix::fcntl::RenameFlags::RENAME_EXCHANGE;
            nix::fcntl::renameat2(AT_FDCWD, workspace, AT_FDCWD, cred_dir, flags)
                .map(|()| Moved::Exchanged)
        }
        Err(e) => Err(e),
    }
    .map_err(|e| log_debug_errno!(e, "Failed to move credentials workspace into place"))
}

fn setup_credentials_internal(
    context: &SetupCredentialsContext<'_>,
    may_reuse: bool,
    cred_dir: &str,
) -> Result {
    let dir_mounted = path_is_mount_point(cred_dir)
        .map_err(|e| log_debug_errno!(e, "Failed to determine if '{cred_dir}' is a mountpoint"))?;

    // Whether a plain directory is empty or was not set up yet, we cannot tell.
    if may_reuse && (dir_mounted || !dir_is_empty(cred_dir, false)?) {
        log_debug!(
            "Credential dir for unit '{}' already set up, skipping.",
            context.unit
        );
        return Ok(());
    }

    let (mfd, fs_fd) = match fsmount_credentials_fs() {
        Err(e) if errno_is_privilege(e) && !dir_mounted => {
            log_full_errno_field!(
                LOG_DEBUG,
                e,
                "Lacking privilege to mount credentials fs, falling back to plain directory."
            );
            return setup_credentials_plain_dir(context, cred_dir);
        }
        r => r.map_err(|e| log_debug_errno!(e, "Failed to mount credentials fs"))?,
    };

    let dfd = fd_reopen(mfd.as_fd(), OFlag::O_DIRECTORY | OFlag::O_CLOEXEC)?;
    let _ = label_fix_full(
        dfd.as_fd(),
        None,
        Some(cred_dir),
        LabelFixFlags::empty(),
        None,
    );
    acquire_credentials(context, dfd.as_fd(), true)?;
    credentials_dir_finalize_permissions(dfd.as_fd(), context.uid, context.gid, true)
        .map_err(|e| log_debug_errno!(e, "Failed to adjust ACLs of credentials dir"))?;

    // Without this the kernel fails to reconfigure a tmpfs that has it set, see
    // https://lore.kernel.org/linux-fsdevel/20251108190930.440685-1-me@yhndnzj.com/
    let _ = fsconfig_set(fs_fd.as_fd(), "noswap", None);
    fsconfig_set(fs_fd.as_fd(), "ro", None)?;
    fsconfig_cmd(fs_fd.as_fd(), FSCONFIG_CMD_RECONFIGURE)?;
    log_debug!("Successfully reconfigured credentials fs to be read only.");

    if dir_mounted {
        // Beneath the existing mount, which replaces it atomically. Needs kernel 6.5.
        let flags = MOVE_MOUNT_F_EMPTY_PATH | MOVE_MOUNT_BENEATH;
        match move_mount(mfd.as_fd(), "", AT_FDCWD, cred_dir, flags) {
            Ok(()) => return umount_cred_dir(cred_dir),
            Err(e @ Errno::EINVAL) => {
                log_debug_errno!(
                    e,
                    "Unable to move credentials fs beneath existing mount '{cred_dir}', unmounting instead"
                );
            }
            Err(e) => {
                return Err(log_debug_errno!(
                    e,
                    "Failed to move credentials fs into place"
                ));
            }
        }
        umount_cred_dir(cred_dir)?;
    }

    move_mount(mfd.as_fd(), "", AT_FDCWD, cred_dir, MOVE_MOUNT_F_EMPTY_PATH)
        .map_err(|e| log_debug_errno!(e, "Failed to move credentials fs into place"))
}

fn umount_cred_dir(cred_dir: &str) -> Result {
    umount_verbose(
        LOG_DEBUG,
        cred_dir,
        MntFlags::MNT_DETACH | MntFlags::UMOUNT_NOFOLLOW,
    )
}

/// Runs in the executor.
pub fn exec_setup_credentials(
    c: &ExecContext,
    cg: Option<&CGroupContext>,
    p: &ExecParameters,
    uid: u32,
    gid: u32,
) -> Result {
    if !exec_params_need_credentials(p) || !exec_context_has_credentials(c) {
        return Ok(());
    }
    let runtime_prefix = p.prefix[ExecDirectoryType::Runtime as usize]
        .as_deref()
        .ok_or(Errno::EINVAL)?;
    let unit = p.unit_id.as_deref().ok_or(Errno::EINVAL)?;

    let ignore_exists = |r| if r == Err(Errno::EEXIST) { Ok(()) } else { r };
    // Everybody can look into this one, but only the user of the service into the one of the unit.
    let q = path_join(&[runtime_prefix, "credentials"]);
    ignore_exists(mkdir_label(&q, 0o755))?;
    let cred_dir = path_join(&[&q, unit]);
    ignore_exists(mkdir_label(&cred_dir, 0o700))?;

    let context = SetupCredentialsContext {
        scope: p.runtime_scope.ok_or(Errno::EINVAL)?,
        exec_context: c,
        unit,
        runtime_prefix,
        received_credentials_directory: p.received_credentials_directory.as_deref(),
        received_encrypted_credentials_directory: p
            .received_encrypted_credentials_directory
            .as_deref(),
        always_ipc: device_nodes_restricted(c, cg),
        uid,
        gid,
    };
    setup_credentials_internal(
        &context,
        !p.flags.contains(ExecFlags::SETUP_CREDENTIALS_FRESH),
        &cred_dir,
    )
    .inspect_err(|_| {
        let _ = std::fs::remove_dir(&cred_dir);
    })
}

fn refresh_credentials_in_namespace_child(cfd: BorrowedFd<'_>, cred_dir: &str) -> Result {
    // setup_namespace() always mounts something there.
    match path_is_mount_point(cred_dir) {
        Ok(true) => {}
        Ok(false) => {
            log_warning!(
                "Credentials tree in the unit mount namespace is masked, skipping refresh."
            );
            return Ok(());
        }
        Err(e @ Errno::ENOENT) => {
            log_full_errno_field!(
                LOG_WARNING,
                e,
                "Credentials tree in the unit mount namespace is masked, skipping refresh."
            );
            return Ok(());
        }
        Err(e) => {
            return Err(log_error_errno!(
                e,
                "Failed to check whether '{cred_dir}' is a mountpoint in unit mount namespace"
            ));
        }
    }

    // Inform the parent that we're good to go.
    loop_write(cfd, 1i32.to_ne_bytes())
        .map_err(|e| log_error_errno!(e, "Failed to write to socket"))?;

    let mfd = receive_one_fd(cfd, 0)
        .map_err(|e| log_error_errno!(e, "Failed to receive credentials tree fd from socket"))?;
    mount_exchange_graceful(mfd.as_fd(), cred_dir, true)
        .map_err(|e| log_error_errno!(e, "Failed to update credentials mount in namespace"))
}

/// Refreshes the credentials of a running unit, for which a second process may have to join its
/// mount namespace. Returns false if they are not there, or hidden from the unit. For a child
/// process of the manager, as this may change its own namespaces.
pub fn unit_refresh_credentials(m: &mut Manager, u: UnitIdx) -> Result<bool> {
    let unit = m[u].id.as_str();
    let runtime_prefix = m.prefix[ExecDirectoryType::Runtime as usize]
        .as_deref()
        .ok_or(Errno::EINVAL)?;
    let cred_dir = path_join(&[runtime_prefix, "credentials", unit]);

    match nix::unistd::access(cred_dir.as_str(), nix::unistd::AccessFlags::F_OK) {
        Ok(()) => {}
        Err(e @ Errno::ENOENT) => {
            log_full_errno_field!(
                LOG_WARNING,
                e,
                "Requested to refresh credentials, but credentials aren't populated, skipping."
            );
            return Ok(false);
        }
        Err(e) => {
            return Err(log_error_errno!(
                e,
                "Failed to check if credentials dir '{cred_dir}' exists"
            ));
        }
    }

    let mut child = None;
    let mut userns_fd = None;
    if let Some(main_pid) = unit_main_pid(m, u).filter(|p| pidref_is_set(p)) {
        let mut which =
            NamespaceSelection::PIDNS | NamespaceSelection::MNTNS | NamespaceSelection::ROOT;
        which.set(NamespaceSelection::USERNS, m.is_user());
        let ns = pidref_namespace_open(main_pid, which).map_err(|e| {
            log_error_errno!(
                e,
                "Failed to open namespace of unit main process '{}'",
                main_pid.pid
            )
        })?;

        let mntns = ns.mntns.as_ref().ok_or(Errno::EINVAL)?;
        let ours = is_our_namespace(mntns.as_fd(), NamespaceType::Mount).map_err(|e| {
            log_error_errno!(
                e,
                "Failed to check if main process resides in a separate mount namespace"
            )
        })?;
        if !ours {
            match fork_refresh_child(m.is_user(), ns.borrow(), &cred_dir)? {
                Some(c) => child = Some(c),
                None => return Ok(false),
            }
        }
        userns_fd = ns.userns;
    }

    let context = SetupCredentialsContext {
        scope: m.runtime_scope,
        exec_context: m[u].exec(),
        unit,
        runtime_prefix,
        received_credentials_directory: m.received_credentials_directory.as_deref(),
        received_encrypted_credentials_directory: m
            .received_encrypted_credentials_directory
            .as_deref(),
        // We are not in the cgroup of the unit, whose BPF programs hence do not concern us.
        always_ipc: false,
        uid: m[u].ref_uid.unwrap_or(sd_basic::user_util::UID_INVALID),
        gid: m[u].ref_gid.unwrap_or(sd_basic::user_util::GID_INVALID),
    };
    setup_credentials_internal(&context, false, &cred_dir)
        .map_err(|e| log_error_errno!(e, "Failed to set up credentials"))?;

    let Some((child, tunnel_fd)) = child else {
        return Ok(true);
    };

    if let Some(userns_fd) = userns_fd {
        // With the permission to clone the mount tree.
        setns(userns_fd, CloneFlags::CLONE_NEWUSER)
            .map_err(|e| log_error_errno!(e, "Failed to enter user namespace"))?;
        unshare(CloneFlags::CLONE_NEWNS)
            .map_err(|e| log_error_errno!(e, "Failed to unshare mount namespace"))?;
    }

    let flags = OPEN_TREE_CLONE | OPEN_TREE_CLOEXEC | libc::AT_SYMLINK_NOFOLLOW as u32;
    let tfd = open_tree(AT_FDCWD, &cred_dir, flags)
        .map_err(|e| log_error_errno!(e, "Failed to clone mount tree at '{cred_dir}'"))?;
    send_one_fd(tunnel_fd.as_fd(), tfd.as_fd(), 0)
        .map_err(|e| log_error_errno!(e, "Failed to send mount fd to child"))?;

    if pidref_wait_for_terminate_and_check(Some("(sd-creds-ns)"), &child, WaitFlags::LOG_ABNORMAL)?
        != 0
    {
        read_errno(tunnel_fd.as_fd())?;
        return Err(Errno::EPROTO);
    }
    Ok(true)
}

/// Returns the child and our end of the socket to it, once it found that the credentials are visible
/// in there. Otherwise `None`.
fn fork_refresh_child(
    is_user: bool,
    ns: NamespaceFds<'_>,
    cred_dir: &str,
) -> Result<Option<(sd_basic::pidref::PidRef, OwnedFd)>> {
    let (ours, theirs) = socketpair(libc::AF_UNIX, libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC, 0)
        .map_err(|e| log_error_errno!(e, "Failed to allocate socket pair"))?;

    // With PrivateUsers=self only the identity of the manager itself is mapped, which we keep then. We
    // still become root if a range is mapped.
    let enter_flags = if is_user {
        NamespaceEnterFlags::KEEP_UID_GID_IF_ROOT_UNMAPPED
    } else {
        NamespaceEnterFlags::empty()
    };
    let r = namespace_fork_full(
        "(sd-creds-ns)",
        "(sd-creds-ns-inner)",
        &mut [std::os::fd::AsRawFd::as_raw_fd(&theirs)],
        ForkFlags::RESET_SIGNALS
            | ForkFlags::DEATHSIG_SIGKILL
            | ForkFlags::CLOSE_ALL_FDS
            | ForkFlags::REOPEN_LOG,
        ns,
        enter_flags,
    )
    .map_err(|e| {
        let level = if errno_is_privilege(e) {
            LOG_WARNING
        } else {
            LOG_ERR
        };
        log_full_errno!(
            level,
            e,
            "Failed to fork off process into unit namespace to refresh credentials"
        )
    })?;
    let child = match r {
        ForkResult::Child(_) => {
            let r = refresh_credentials_in_namespace_child(theirs.as_fd(), cred_dir);
            report_errno_and_exit(theirs.as_fd(), r)
        }
        ForkResult::Parent(child) => child,
    };
    drop(theirs);

    let mut buf = [0; 4];
    let n = loop_read(ours.as_fd(), &mut buf, false)
        .map_err(|e| log_error_errno!(e, "Failed to read from socket"))?;
    match (n, i32::from_ne_bytes(buf)) {
        // It exited without a word, or the credentials are hidden. The exit status tells.
        (0, _) | (4, 0) => {
            if pidref_wait_for_terminate_and_check(Some("(sd-creds-ns)"), &child, WaitFlags::LOG)?
                != 0
            {
                return Err(Errno::EPROTO);
            }
            Ok(None)
        }
        (4, r) if r < 0 => Err(Errno::from_raw(-r)),
        (4, _) => Ok(Some((child, ours))),
        (n, _) => Err(sd_basic::log_full_synthetic!(
            LOG_ERR,
            Errno::EIO,
            "Received unexpected amount of bytes ({n}) while reading errno."
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credential_mount_points() {
        assert!(mount_point_is_credentials(
            "/run",
            "/run/credentials/foo.service"
        ));
        assert!(mount_point_is_credentials("/run", "/run/credentials"));
        assert!(!mount_point_is_credentials("/run", "/run/systemd"));
        assert!(!mount_point_is_credentials(
            "/run/user/1000",
            "/run/credentials/foo.service"
        ));
    }

    #[test]
    fn later_settings_replace_earlier_ones() {
        let mut c = ExecContext::default();
        assert!(!exec_context_has_credentials(&c));
        exec_context_put_load_credential(&mut c, "a", "/x", false).unwrap();
        exec_context_put_load_credential(&mut c, "b", "/y", false).unwrap();
        exec_context_put_load_credential(&mut c, "a", "/z", true).unwrap();
        assert_eq!(c.load_credentials.keys().collect::<Vec<_>>(), ["a", "b"]);
        assert_eq!(
            (
                c.load_credentials["a"].path.as_str(),
                c.load_credentials["a"].encrypted
            ),
            ("/z", true)
        );
        exec_context_put_import_credential(&mut c, "foo.*", Some("")).unwrap();
        exec_context_put_import_credential(&mut c, "foo.*", None).unwrap();
        exec_context_put_import_credential(&mut c, "foo.*", Some("bar.")).unwrap();
        assert_eq!(c.import_credentials.len(), 2);
    }
}
