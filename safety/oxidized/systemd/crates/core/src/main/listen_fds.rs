//! Descriptors passed to us with the `$LISTEN_FDS` protocol by a supervisor that kept them while
//! we were restarted, like systemd-nspawn or the manager of the host.

use std::collections::{BTreeMap, HashMap};
use std::os::fd::{AsRawFd, IntoRawFd, OwnedFd};

use sd_basic::env_util::secure_getenv;
use sd_basic::extract_word::ExtractFlags;
use sd_basic::fdset::FdSet;
use sd_basic::fileio::{ReadFullFileFlags, read_full_fd};
use sd_basic::parse_util::{parse_pid, safe_atou, safe_atou64};
use sd_basic::pidfd_util::pidfd_get_inode_id_self_cached;
use sd_basic::process_util::getpid_cached;
use sd_basic::sd_daemon::SD_LISTEN_FDS_START;
use sd_basic::strv::strv_split_full;
use sd_basic::unit_name::{UnitNameFlags, unit_name_is_valid};
use sd_basic::{Errno, Result, log_debug, log_debug_errno, log_warning, log_warning_errno};
use serde_json::Value;
use systemd_core::manager::ListenFdsTag;
use systemd_core::service::{SERVICE_FDSTORE_MAPPING_FDNAME, SERVICE_FDSTORE_SUB_FDNAME_PREFIX};

/// The names of the descriptors, the first one being `SD_LISTEN_FDS_START`. `ENXIO` if there are
/// none for us.
fn parse_listen_fds_env() -> Result<Vec<String>> {
    let e = secure_getenv("LISTEN_PID").ok_or(Errno::ENXIO)?;
    let pid = parse_pid(&e).map_err(|r| log_debug_errno!(r, "Failed to parse LISTEN_PID={e}"))?;
    if pid != getpid_cached() {
        log_debug!(
            "LISTEN_PID={e} does not match our own PID {}, ignoring.",
            getpid_cached()
        );
        return Err(Errno::EINVAL);
    }

    if let Some(e) = secure_getenv("LISTEN_PIDFDID") {
        let pidfdid = safe_atou64(&e)
            .map_err(|r| log_debug_errno!(r, "Failed to parse LISTEN_PIDFDID={e}"))?;
        if let Ok(own_pidfdid) = pidfd_get_inode_id_self_cached()
            && pidfdid != own_pidfdid
        {
            log_debug!(
                "LISTEN_PIDFDID={e} does not match our own pidfdid {own_pidfdid}, ignoring."
            );
            return Err(Errno::EINVAL);
        }
    }

    let e = secure_getenv("LISTEN_FDS").ok_or(Errno::ENXIO)?;
    let n_fds = safe_atou(&e)
        .map_err(|r| log_debug_errno!(r, "Failed to parse LISTEN_FDS= value '{e}'"))?;
    if n_fds == 0 {
        return Err(Errno::ENXIO);
    }
    if n_fds > (i32::MAX - SD_LISTEN_FDS_START) as u32 {
        log_debug!("Invalid number of fds in LISTEN_FDS= value '{e}'");
        return Err(Errno::EINVAL);
    }

    let e = secure_getenv("LISTEN_FDNAMES").ok_or(Errno::ENXIO)?;
    let names = strv_split_full(&e, Some(":"), ExtractFlags::DONT_COALESCE_SEPARATORS)
        .map_err(|r| log_debug_errno!(r, "Failed to parse LISTEN_FDNAMES={e}"))?;
    if names.len() != n_fds as usize {
        log_debug!(
            "Mismatch between number of LISTEN_FDS= and LISTEN_FDNAMES= entries: {n_fds} vs {}",
            names.len()
        );
        return Err(Errno::EINVAL);
    }
    Ok(names)
}

/// `{ "unit-name.service": [ { "name": "fdname1", "index": 1 }, ... ], ... }`, by index.
fn parse_listen_fds_mapping(data: &[u8]) -> Result<HashMap<u64, ListenFdsTag>> {
    let root = match serde_json::from_slice(data) {
        Ok(Value::Object(root)) => root,
        _ => {
            return Err(log_warning_errno!(
                Errno::EINVAL,
                "Failed to parse fdstore-mapping JSON"
            ));
        }
    };

    let mut index_to_tag = HashMap::new();
    for (unit_id, fds_json) in &root {
        if !unit_name_is_valid(unit_id, UnitNameFlags::ANY) {
            log_warning!("fdstore-mapping has invalid unit name '{unit_id}', skipping.");
            continue;
        }
        for entry in fds_json.as_array().into_iter().flatten() {
            let name = entry.get("name").and_then(Value::as_str);
            // Numbers of 64 bit may be written as strings.
            let index = entry
                .get("index")
                .and_then(|i| i.as_u64().or_else(|| safe_atou64(i.as_str()?).ok()));
            let (Some(name), Some(index)) = (name, index) else {
                log_warning!(
                    "fdstore-mapping entry for unit '{unit_id}' lacks name or index, skipping."
                );
                continue;
            };
            if index == 0 {
                log_warning!(
                    "fdstore-mapping entry for unit '{unit_id}' name '{name}' has zero index, skipping."
                );
                continue;
            }
            if index_to_tag.contains_key(&index) {
                return Err(log_warning_errno!(
                    Errno::EEXIST,
                    "Failed to insert fdstore-mapping entry into hashmap"
                ));
            }
            index_to_tag.insert(
                index,
                ListenFdsTag {
                    unit_id: unit_id.clone(),
                    fdname: name.to_owned(),
                    index,
                },
            );
        }
    }
    Ok(index_to_tag)
}

fn read_mapping(fd: &OwnedFd) -> Result<HashMap<u64, ListenFdsTag>> {
    use std::os::fd::AsFd;

    // From the beginning, wherever the position of the descriptor is.
    let data = read_full_fd(fd.as_fd(), Some(0), None, ReadFullFileFlags::empty())
        .map_err(|e| log_warning_errno!(e, "Failed to parse fdstore-mapping JSON"))?;
    parse_listen_fds_mapping(&data)
}

/// Moves the descriptors that belong to a unit from `fds` to the return value, which owns them. They
/// are called `sub-fdstore-INDEX`, and a memory file with a name of its own tells what for.
pub fn collect_listen_fds_named(fds: &mut FdSet) -> BTreeMap<i32, ListenFdsTag> {
    let names = match parse_listen_fds_env() {
        Ok(names) => names,
        Err(e) => {
            if e != Errno::ENXIO {
                log_warning_errno!(e, "Failed to parse LISTEN_FDS environment, ignoring");
            }
            return BTreeMap::new();
        }
    };
    let numbered = || names.iter().zip(SD_LISTEN_FDS_START..);

    let mapping =
        numbered().find(|(name, fd)| *name == SERVICE_FDSTORE_MAPPING_FDNAME && fds.contains(*fd));
    let mut index_to_tag = match mapping.and_then(|(_, fd)| fds.remove(fd).ok()) {
        Some(fd) => read_mapping(&fd).unwrap_or_default(),
        None => HashMap::new(),
    };

    let mut named_fds = BTreeMap::new();
    for (name, fd) in numbered() {
        let index = name
            .strip_prefix(SERVICE_FDSTORE_SUB_FDNAME_PREFIX)
            .and_then(|s| safe_atou64(s).ok());
        let Some(index) = index.filter(|_| fds.contains(fd)) else {
            continue;
        };
        if let Some(tag) = index_to_tag.remove(&index)
            && let Ok(owned) = fds.remove(fd)
        {
            debug_assert_eq!(owned.as_raw_fd(), fd, "not the descriptor asked for");
            named_fds.insert(owned.into_raw_fd(), tag);
        }
    }
    named_fds
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mapping_is_by_index() {
        let m = parse_listen_fds_mapping(
            br#"{ "a.service": [ { "name": "x", "index": 1, "more": true }, { "name": "y", "index": "2" } ],
                  "b@c.service": [ { "name": "x", "index": 3 }, { "name": "none" }, { "name": "z", "index": 0 } ],
                  "invalid": [ { "name": "q", "index": 9 } ] }"#,
        )
        .unwrap();
        let mut l: Vec<_> = m
            .values()
            .map(|t| (t.index, t.unit_id.as_str(), t.fdname.as_str()))
            .collect();
        l.sort_unstable();
        assert_eq!(
            l,
            [
                (1, "a.service", "x"),
                (2, "a.service", "y"),
                (3, "b@c.service", "x")
            ]
        );
    }

    #[test]
    fn mapping_has_to_be_an_object() {
        assert_eq!(parse_listen_fds_mapping(b"[]").err(), Some(Errno::EINVAL));
        assert_eq!(parse_listen_fds_mapping(b"{").err(), Some(Errno::EINVAL));
    }
}
