//! `src/shared/machine-bind-user.c`: records of users of the host for a container or virtual machine.

use std::fs::File;
use std::io::BufReader;

use nix::fcntl::OFlag;
use sd_basic::chase::{ChaseFlags, chase_and_open};
use sd_basic::json::{Map, Value, json};
use sd_basic::path_util::path_join;
use sd_basic::user_util::{
    MAP_UID_MAX, MAP_UID_MIN, fgetgrent_sane, fgetpwent_sane, strerror_group, strerror_user,
    uid_is_valid,
};
use sd_basic::{Errno, Result, log_error_errno, log_error_errno_field};
use sd_shared::log_error_synthetic;
use sd_userdb::userdb::{UserDBFlags, groupdb_by_gid, userdb_by_name};
use sd_userdb::{GroupRecord, UserRecord};

pub struct MachineBindUserData {
    /// The host's version of the user.
    pub host_user: UserRecord,
    pub host_group: GroupRecord,
    /// The machine's version of it.
    pub payload_user: UserRecord,
    pub payload_group: GroupRecord,
}

#[derive(Default)]
pub struct MachineBindUserContext {
    pub data: Vec<MachineBindUserData>,
}

/// What must not be in use in the machine yet.
#[derive(Clone, Copy)]
enum Key<'a> {
    Name(&'a str),
    Id(u32),
}

impl Key<'_> {
    fn matches(self, name: &str, id: u32) -> bool {
        match self {
            Key::Name(n) => n == name,
            Key::Id(i) => i == id,
        }
    }
}

/// `None` without such a file, which has no users then.
fn open_etc(directory: Option<&str>, path: &str) -> Result<Option<BufReader<File>>> {
    let Some(directory) = directory else {
        return Ok(None);
    };
    match chase_and_open(
        path,
        Some(directory),
        ChaseFlags::PREFIX_ROOT,
        OFlag::O_RDONLY | OFlag::O_CLOEXEC,
    ) {
        Ok(fd) => Ok(Some(BufReader::new(File::from(fd)))),
        Err(Errno::ENOENT) => Ok(None),
        Err(e) => Err(log_error_errno!(e, "Failed to open {path} of machine")),
    }
}

fn check_etc_passwd_collisions(directory: Option<&str>, key: Key<'_>) -> Result<bool> {
    let Some(mut f) = open_etc(directory, "/etc/passwd")? else {
        return Ok(false);
    };
    while let Some(pw) = fgetpwent_sane(&mut f)
        .map_err(|e| log_error_errno!(e, "Failed to iterate through /etc/passwd of machine"))?
    {
        if key.matches(&pw.name, pw.uid) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn check_etc_group_collisions(directory: Option<&str>, key: Key<'_>) -> Result<bool> {
    let Some(mut f) = open_etc(directory, "/etc/group")? else {
        return Ok(false);
    };
    while let Some(gr) = fgetgrent_sane(&mut f)
        .map_err(|e| log_error_errno!(e, "Failed to iterate through /etc/group of machine"))?
    {
        if key.matches(&gr.name, gr.gid) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// How users look in the machine. With `shell_copy` they keep their shell, otherwise they get this one,
/// or the default of the machine.
struct Conversion<'a> {
    directory: Option<&'a str>,
    shell: Option<&'a str>,
    shell_copy: bool,
    home_mount_directory: &'a str,
    groups: &'a [String],
}

impl Conversion<'_> {
    fn convert_user(
        &self,
        u: &UserRecord,
        g: &GroupRecord,
        allocate_uid: libc::uid_t,
    ) -> Result<(UserRecord, GroupRecord)> {
        let shell = if self.shell_copy {
            u.shell.as_deref()
        } else {
            self.shell
        };
        let user_name = u.user_name.as_deref().unwrap_or_default();
        let group_name = g.group_name.as_deref().unwrap_or_default();

        if check_etc_passwd_collisions(self.directory, Key::Name(user_name))? {
            return Err(log_error_synthetic!(
                Errno::EBUSY,
                "Sorry, the user '{user_name}' already exists in the machine."
            ));
        }
        if check_etc_group_collisions(self.directory, Key::Name(group_name))? {
            return Err(log_error_synthetic!(
                Errno::EBUSY,
                "Sorry, the group '{group_name}' already exists in the machine."
            ));
        }

        let mut privileged = Map::new();
        let p = u.json.get("privileged");
        if !u.hashed_password.is_empty()
            && let Some(hp) = p.and_then(|p| p.get("hashedPassword"))
        {
            privileged.insert("hashedPassword".into(), hp.clone());
        }
        if let Some(ssh) = p.and_then(|p| p.get("sshAuthorizedKeys")) {
            privileged.insert("sshAuthorizedKeys".into(), ssh.clone());
        }

        let mut user = Map::new();
        user.insert("userName".into(), user_name.into());
        user.insert("uid".into(), allocate_uid.into());
        user.insert("gid".into(), allocate_uid.into());
        if let Some(d) = u.disposition {
            user.insert("disposition".into(), d.as_str().into());
        }
        user.insert(
            "homeDirectory".into(),
            path_join(&[self.home_mount_directory, user_name]).into(),
        );
        user.insert("service".into(), "io.systemd.NSpawn".into());
        if let Some(shell) = shell.filter(|s| !s.is_empty()) {
            user.insert("shell".into(), shell.into());
        }
        user.insert("memberOf".into(), self.groups.into());
        user.insert("privileged".into(), privileged.into());
        let converted_user = UserRecord::build(Value::from(user))
            .map_err(|e| log_error_errno!(e, "Failed to build machine user record"))?;

        let mut group = json!({"groupName": group_name, "gid": allocate_uid});
        if let Some(d) = g.disposition {
            group["disposition"] = d.as_str().into();
        }
        group["service"] = "io.systemd.NSpawn".into();
        let converted_group = GroupRecord::build(group)
            .map_err(|e| log_error_errno!(e, "Failed to build machine group record"))?;

        Ok((converted_user, converted_group))
    }
}

/// The first one from `current_uid` on that is free in the machine, both as UID and as GID.
fn find_free_uid(directory: Option<&str>, current_uid: &mut libc::uid_t) -> Result {
    loop {
        if *current_uid > MAP_UID_MAX {
            return Err(log_error_synthetic!(
                Errno::EBUSY,
                "No suitable available UID in range {MAP_UID_MIN}…{MAP_UID_MAX} in machine detected, can't map user."
            ));
        }
        let key = Key::Id(*current_uid);
        if !check_etc_passwd_collisions(directory, key)?
            && !check_etc_group_collisions(directory, key)?
        {
            return Ok(());
        }
        *current_uid += 1;
    }
}

/// Finds the users of the host, and makes minimal records of them and their groups for the machine,
/// with a UID and GID that is free there. `None` if there are no users to bind.
pub fn machine_bind_user_prepare(
    directory: Option<&str>,
    bind_user: &[String],
    bind_user_shell: Option<&str>,
    bind_user_shell_copy: bool,
    bind_user_home_mount_directory: &str,
    bind_user_groups: &[String],
) -> Result<Option<MachineBindUserContext>> {
    if bind_user.is_empty() {
        return Ok(None);
    }

    let conversion = Conversion {
        directory,
        shell: bind_user_shell,
        shell_copy: bind_user_shell_copy,
        home_mount_directory: bind_user_home_mount_directory,
        groups: bind_user_groups,
    };
    let flags = UserDBFlags::DONT_SYNTHESIZE_INTRINSIC | UserDBFlags::DONT_SYNTHESIZE_FOREIGN;
    let mut c = MachineBindUserContext::default();
    let mut current_uid = MAP_UID_MIN;

    for n in bind_user {
        let u = userdb_by_name(n, None, flags).map_err(|e| {
            if e == Errno::ENOEXEC {
                return log_error_errno_field!(e, "User '{n}' did not pass filter.");
            }
            log_error_errno_field!(e, "Failed to resolve user '{n}': {}", strerror_user(e));
            e
        })?;
        let user_name = u.user_name.clone().unwrap_or_default();

        // Our records only add something, usually after /etc/passwd, so they could not override root
        // and nobody anyway. The check for collisions above does not cover machines where all system
        // users are synthesized, and nobody has different names, hence this looks at the UID.
        if u.is_root() {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "Mapping 'root' user not supported, sorry."
            ));
        }
        if u.is_nobody() {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "Mapping 'nobody' user not supported, sorry."
            ));
        }
        if !uid_is_valid(u.uid) {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "Cannot bind user with no UID, refusing."
            ));
        }

        let g = groupdb_by_gid(u.gid(), None, flags).map_err(|e| {
            if e == Errno::ENOEXEC {
                return log_error_errno_field!(
                    e,
                    "Group of user '{user_name}' did not pass filter."
                );
            }
            log_error_errno_field!(
                e,
                "Failed to resolve group of user '{user_name}': {}",
                strerror_group(e)
            );
            e
        })?;

        // This only makes sense for users with a group of their own. Whether it is one cannot be told,
        // so the name has to do.
        if u.user_name != g.group_name {
            return Err(log_error_synthetic!(
                Errno::EOPNOTSUPP,
                "Sorry, mapping users without private groups is currently not supported."
            ));
        }

        find_free_uid(directory, &mut current_uid)?;
        let (payload_user, payload_group) = conversion.convert_user(&u, &g, current_uid)?;
        c.data.push(MachineBindUserData {
            host_user: u,
            host_group: g,
            payload_user,
            payload_group,
        });
        current_uid += 1;
    }

    Ok(Some(c))
}

#[cfg(test)]
mod tests {
    use super::*;
    use sd_basic::tmpfile_util::mkdtemp_malloc;

    #[test]
    fn free_uids_are_in_neither_database() {
        let root = mkdtemp_malloc(None).unwrap();
        let mut uid = MAP_UID_MIN;
        assert_eq!(find_free_uid(Some(&root), &mut uid), Ok(()));
        assert_eq!(uid, MAP_UID_MIN);

        std::fs::create_dir(format!("{root}/etc")).unwrap();
        std::fs::write(
            format!("{root}/etc/passwd"),
            format!("a:x:{MAP_UID_MIN}:1:::\n"),
        )
        .unwrap();
        std::fs::write(
            format!("{root}/etc/group"),
            format!("b:x:{}:\n", MAP_UID_MIN + 1),
        )
        .unwrap();
        assert_eq!(find_free_uid(Some(&root), &mut uid), Ok(()));
        assert_eq!(uid, MAP_UID_MIN + 2);
        assert_eq!(
            check_etc_passwd_collisions(Some(&root), Key::Name("a")),
            Ok(true)
        );
        assert_eq!(
            check_etc_passwd_collisions(Some(&root), Key::Name("b")),
            Ok(false)
        );
        assert_eq!(
            check_etc_group_collisions(Some(&root), Key::Name("b")),
            Ok(true)
        );

        uid = MAP_UID_MAX + 1;
        assert_eq!(find_free_uid(Some(&root), &mut uid), Err(Errno::EBUSY));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn records_are_minimal() {
        let u = UserRecord::build(json!({
            "userName": "lennart", "uid": 1000, "gid": 1000, "disposition": "regular", "realName": "L",
            "shell": "/bin/zsh", "privileged": {"hashedPassword": ["$6$x"], "passwordHint": "no"},
        }))
        .unwrap();
        let g = GroupRecord::build(json!({"groupName": "lennart", "gid": 1000})).unwrap();
        let groups = ["wheel".to_string()];
        let mut conversion = Conversion {
            directory: None,
            shell: None,
            shell_copy: true,
            home_mount_directory: "/run/host/home",
            groups: &groups,
        };
        let (cu, cg) = conversion.convert_user(&u, &g, 60514).unwrap();
        assert_eq!(
            cu.json,
            json!({
                "userName": "lennart", "uid": 60514, "gid": 60514, "disposition": "regular",
                "homeDirectory": "/run/host/home/lennart", "service": "io.systemd.NSpawn", "shell": "/bin/zsh",
                "memberOf": ["wheel"], "privileged": {"hashedPassword": ["$6$x"]},
            })
        );
        assert_eq!(
            cg.json,
            json!({"groupName": "lennart", "gid": 60514, "service": "io.systemd.NSpawn"})
        );

        conversion.shell_copy = false;
        assert_eq!(
            conversion.convert_user(&u, &g, 60514).unwrap().0.shell,
            None
        );
    }
}
