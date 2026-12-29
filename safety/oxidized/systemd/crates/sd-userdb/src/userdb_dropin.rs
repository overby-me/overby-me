//! `src/shared/userdb-dropin.c`: users and groups that are defined by files.

use std::fs::File;

use libc::{gid_t, uid_t};
use sd_basic::errno::{errno_is_privilege, errno_of};
use sd_basic::fileio::search_and_fopen;
use sd_basic::path_util::{filename_is_valid, path_extract_directory};
use sd_basic::{Errno, Result};
use sd_varlink::json::{self, ParseFlags, Value};

use crate::group_record::GroupRecord;
use crate::user_record::{UserRecord, UserRecordLoadFlags as L};
use crate::userdb::UserDBFlags;

/// The usual places, and what the host passed to a container.
pub const USERDB_DROPIN_DIRS: [&str; 5] = [
    "/etc/userdb/",
    "/run/userdb/",
    "/run/host/userdb/",
    "/usr/local/lib/userdb/",
    "/usr/lib/userdb/",
];

/// A record as it is in its files, and whether its privileged part is complete.
///
/// `kind` is "user" or "group". The privileged part comes from a file of its own, which only root
/// and the user should be able to read. It takes the place of the shadow files.
fn load_json(
    f: &mut File,
    path: &str,
    id: &str,
    kind: &str,
    flags: UserDBFlags,
) -> Result<(Value, bool)> {
    let mut v = json::parse_file(f, Some(path), ParseFlags::empty())?;
    if flags.contains(UserDBFlags::SUPPRESS_SHADOW) {
        return Ok((v, false));
    }
    let privileged = format!("{}/{id}.{kind}-privileged", path_extract_directory(path)?);
    let have_privileged = match File::open(&privileged).map_err(|e| errno_of(&e)) {
        Err(e) if errno_is_privilege(e) => false,
        // Nothing is missing if there is nothing.
        Err(Errno::ENOENT) => true,
        Err(e) => return Err(e),
        Ok(mut f) => {
            let part = json::parse_file(&mut f, Some(&privileged), ParseFlags::empty())?;
            json::merge_object(&mut v, &part)?;
            true
        }
    };
    Ok((v, have_privileged))
}

fn load_flags(have_privileged: bool) -> L {
    let mut flags = L::REQUIRE_REGULAR
        | L::ALLOW_PER_MACHINE
        | L::ALLOW_BINDING
        | L::ALLOW_SIGNATURE
        | L::PERMISSIVE;
    flags.set(L::ALLOW_PRIVILEGED, have_privileged);
    flags
}

/// The file at `path`, or the first one called `filename` in the usual places. `ESRCH` if there is
/// none, like for any other user that does not exist.
fn open(filename: &str, path: Option<&str>) -> Result<(File, String)> {
    match path {
        Some(path) => File::open(path)
            .map(|f| (f, path.to_owned()))
            .map_err(|e| errno_of(&e)),
        None => search_and_fopen(filename, None, &USERDB_DROPIN_DIRS.map(str::to_owned)),
    }
    .map_err(|e| if e == Errno::ENOENT { Errno::ESRCH } else { e })
}

fn load_user(
    filename: &str,
    path: Option<&str>,
    id: &str,
    flags: UserDBFlags,
) -> Result<UserRecord> {
    let (mut f, path) = open(filename, path)?;
    let (v, have_privileged) = load_json(&mut f, &path, id, "user", flags)?;
    let mut u = UserRecord::load(&v, load_flags(have_privileged))?;
    u.incomplete = !have_privileged;
    Ok(u)
}

pub fn dropin_user_record_by_name(
    name: &str,
    path: Option<&str>,
    flags: UserDBFlags,
) -> Result<UserRecord> {
    let filename = format!("{name}.user");
    if path.is_none() && !filename_is_valid(&filename) {
        return Err(Errno::ESRCH);
    }
    let u = load_user(&filename, path, name, flags)?;
    if u.matches_user_name(name) {
        Ok(u)
    } else {
        Err(Errno::EINVAL)
    }
}

pub fn dropin_user_record_by_uid(
    uid: uid_t,
    path: Option<&str>,
    flags: UserDBFlags,
) -> Result<UserRecord> {
    let u = load_user(&format!("{uid}.user"), path, &uid.to_string(), flags)?;
    if u.uid == uid {
        Ok(u)
    } else {
        Err(Errno::EINVAL)
    }
}

fn load_group(
    filename: &str,
    path: Option<&str>,
    id: &str,
    flags: UserDBFlags,
) -> Result<GroupRecord> {
    let (mut f, path) = open(filename, path)?;
    let (v, have_privileged) = load_json(&mut f, &path, id, "group", flags)?;
    let mut g = GroupRecord::load(&v, load_flags(have_privileged))?;
    g.incomplete = !have_privileged;
    Ok(g)
}

pub fn dropin_group_record_by_name(
    name: &str,
    path: Option<&str>,
    flags: UserDBFlags,
) -> Result<GroupRecord> {
    let filename = format!("{name}.group");
    if path.is_none() && !filename_is_valid(&filename) {
        return Err(Errno::ESRCH);
    }
    let g = load_group(&filename, path, name, flags)?;
    if g.matches_group_name(name) {
        Ok(g)
    } else {
        Err(Errno::EINVAL)
    }
}

pub fn dropin_group_record_by_gid(
    gid: gid_t,
    path: Option<&str>,
    flags: UserDBFlags,
) -> Result<GroupRecord> {
    let g = load_group(&format!("{gid}.group"), path, &gid.to_string(), flags)?;
    if g.gid == gid {
        Ok(g)
    } else {
        Err(Errno::EINVAL)
    }
}
