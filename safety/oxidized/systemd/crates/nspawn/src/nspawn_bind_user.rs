//! `src/nspawn/nspawn-bind-user.c`: `--bind-user=`

use std::os::fd::AsFd;

use nix::fcntl::{AT_FDCWD, AtFlags, OFlag};
use sd_basic::chase::{ChaseFlags, chase_and_open};
use sd_basic::fileio::{WriteStringFileFlags, write_string_file};
use sd_basic::io_util::loop_write;
use sd_basic::json::Value;
use sd_basic::path_util::path_join;
use sd_basic::{Result, log_error_errno};
use sd_machine_shared::machine_bind_user::MachineBindUserContext;
use sd_userdb::UserRecordLoadFlags;
use sd_varlink::json::{FormatFlags, format as json_format};

use crate::nspawn::options::Args;

/// Writes the record to a file that has the name of the user, with a symlink that has the number.
fn write_and_symlink(
    args: &Args,
    root: &str,
    v: &Value,
    name: &str,
    uid: libc::uid_t,
    suffix: &str,
    extra_flags: WriteStringFileFlags,
) -> Result {
    let j = json_format(v, FormatFlags::NEWLINE)
        .map_err(|e| log_error_errno!(e, "Failed to format user record JSON"))?;
    let f = format!("{name}{suffix}");
    let p = path_join(&[root, "/run/host/userdb/", &f]);
    let q = format!("{root}/run/host/userdb/{uid}{suffix}");

    nix::unistd::symlinkat(f.as_str(), AT_FDCWD, q.as_str())
        .map_err(|e| log_error_errno!(e, "Failed to create symlink '{q}'"))?;
    args.userns_lchown(&q, 0, 0)
        .map_err(|e| log_error_errno!(e, "Failed to adjust access mode of '{q}'"))?;

    write_string_file(&p, &j, WriteStringFileFlags::CREATE | extra_flags)
        .map_err(|e| log_error_errno!(e, "Failed to write {p}"))?;
    args.userns_lchown(&p, 0, 0)
        .map_err(|e| log_error_errno!(e, "Failed to adjust access mode of '{p}'"))
}

fn write_membership(args: &Args, root: &str, user: &str, group: &str) -> Result {
    let p = path_join(&["/run/host/userdb/", &format!("{user}:{group}.membership")]);
    let fd = chase_and_open(
        &p,
        Some(root),
        ChaseFlags::PREFIX_ROOT | ChaseFlags::NO_AUTOFS,
        OFlag::O_WRONLY | OFlag::O_CREAT | OFlag::O_CLOEXEC,
    )
    .map_err(|e| log_error_errno!(e, "Failed to create {p}"))?;
    args.userns_chown_at(fd.as_fd(), "", 0, 0, AtFlags::empty())
        .map_err(|e| log_error_errno!(e, "Failed to adjust access mode of '{p}'"))?;
    loop_write(fd.as_fd(), "{}\n")
        .map_err(|e| log_error_errno!(e, "Failed to write empty JSON object into {p}"))
}

fn is_blank_object(v: &Value) -> bool {
    v.is_null() || v.as_object().is_some_and(|o| o.is_empty())
}

/// Puts the records where nss-systemd of the container finds them, those with secrets apart.
pub fn bind_user_setup(args: &Args, c: Option<&MachineBindUserContext>, root: &str) -> Result {
    let strip_flags = UserRecordLoadFlags::LOAD_MASK_PRIVILEGED | UserRecordLoadFlags::PERMISSIVE;
    let shadow_flags = UserRecordLoadFlags::EXTRACT_PRIVILEGED
        | UserRecordLoadFlags::EMPTY_OK
        | UserRecordLoadFlags::PERMISSIVE;
    let private = WriteStringFileFlags::MODE_0600;
    let public = WriteStringFileFlags::empty();

    let Some(c) = c.filter(|c| !c.data.is_empty()) else {
        return Ok(());
    };

    args.make_run_host(root)?;
    for d in ["/run/host/home", "/run/host/userdb"] {
        args.userns_mkdir(Some(root), d, 0o755, 0, 0)
            .map_err(|e| log_error_errno!(e, "Failed to create {d}"))?;
    }

    for d in &c.data {
        let group = &d.payload_group;
        let name = group.group_name.as_deref().unwrap_or_default();
        let shadow = group.clone_with(shadow_flags).map_err(|e| {
            log_error_errno!(
                e,
                "Failed to extract privileged information from group record"
            )
        })?;
        if !is_blank_object(&shadow.json) {
            write_and_symlink(
                args,
                root,
                &shadow.json,
                name,
                group.gid,
                ".group-privileged",
                private,
            )?;
        }
        let stripped = group.clone_with(strip_flags).map_err(|e| {
            log_error_errno!(
                e,
                "Failed to strip privileged information from group record"
            )
        })?;
        write_and_symlink(
            args,
            root,
            &stripped.json,
            name,
            group.gid,
            ".group",
            public,
        )?;
        for u in &stripped.members {
            write_membership(args, root, u, name)?;
        }

        let user = &d.payload_user;
        let name = user.user_name.as_deref().unwrap_or_default();
        let shadow = user.clone_with(shadow_flags).map_err(|e| {
            log_error_errno!(
                e,
                "Failed to extract privileged information from user record"
            )
        })?;
        if !is_blank_object(&shadow.json) {
            write_and_symlink(
                args,
                root,
                &shadow.json,
                name,
                user.uid,
                ".user-privileged",
                private,
            )?;
        }
        let stripped = user.clone_with(strip_flags).map_err(|e| {
            log_error_errno!(e, "Failed to strip privileged information from user record")
        })?;
        write_and_symlink(args, root, &stripped.json, name, user.uid, ".user", public)?;
        for g in &stripped.member_of {
            write_membership(args, root, name, g)?;
        }
    }

    Ok(())
}
