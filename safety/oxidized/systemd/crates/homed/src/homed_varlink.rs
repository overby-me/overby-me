//! `src/home/homed-varlink.c`: the users as part of the user database

use sd_basic::strv::strv_contains;
use sd_basic::user_util::{UID_INVALID, uid_is_valid};
use sd_basic::{Result, log_debug_errno};
use sd_home_shared::group_record_synthesize;
use sd_userdb::{GroupRecord, UserRecordMask as M};
use sd_varlink::json::{self, Builder, DispatchField, RELAX, Value, VariantType};
use sd_varlink::{MethodFlags, dispatch_table};

use crate::homed_home::{Home, home_augment_status};
use crate::homed_home_bus::record_flags;
use crate::homed_manager::{Link, Manager, manager_get_home_by_name};

const BAD_SERVICE: &str = "io.systemd.UserDatabase.BadService";
const NO_RECORD_FOUND: &str = "io.systemd.UserDatabase.NoRecordFound";
const CONFLICTING_RECORD_FOUND: &str = "io.systemd.UserDatabase.ConflictingRecordFound";

struct LookupParameters {
    user_name: Option<String>,
    group_name: Option<String>,
    /// The GID if it is about groups, which is always the same.
    id: u32,
    service: Option<String>,
}

/// `None` if the client got an error already.
fn dispatch(
    m: &Manager,
    link: &Link,
    parameters: &Value,
    table: &[DispatchField<LookupParameters>],
) -> Result<Option<LookupParameters>> {
    let mut p = LookupParameters {
        user_name: None,
        group_name: None,
        id: UID_INVALID,
        service: None,
    };
    link.dispatch(parameters, table, &mut p)?;
    if p.service != m.userdb_service {
        link.error(BAD_SERVICE, Value::Null)?;
        return Ok(None);
    }
    link.set_sentinel(Some(NO_RECORD_FOUND))?;
    Ok(Some(p))
}

fn client_is_trusted(link: &Link, h: &Home) -> bool {
    match link.peer_uid() {
        Ok(uid) => uid == 0 || uid == h.uid,
        Err(e) => {
            log_debug_errno!(e, "Unable to query peer UID, ignoring");
            false
        }
    }
}

fn build_user_json(link: &Link, h: &Home) -> Result<Value> {
    let augmented = home_augment_status(h, record_flags(client_is_trusted(link, h)))?;
    // Keeps names and hashes of passwords out of the debug log. It holds for the next reply only.
    link.set_output_sensitive();
    Ok(Builder::new()
        .pair("record", augmented.json)
        .boolean("incomplete", augmented.incomplete)
        .build())
}

#[expect(
    clippy::panic_in_result_fn,
    reason = "upstream asserts this as well: nothing that is secret may get out"
)]
fn build_group_json(_: &Link, h: &Home) -> Result<Value> {
    let mut g = GroupRecord::new();
    group_record_synthesize(&mut g, &h.record)?;
    assert!(
        !g.mask.intersects(M::SECRET | M::PRIVILEGED),
        "groups have nothing to hide"
    );
    Ok(Builder::new().pair("record", g.json).build())
}

/// `home_user_match_lookup_parameters()`, `home_group_match_lookup_parameters()`
fn matches(h: &Home, name: Option<&str>, id: u32) -> bool {
    name.is_none_or(|n| h.record.matches_user_name(n)) && (!uid_is_valid(id) || h.uid == id)
}

/// The record with this ID or name, or without either all of them.
fn get_records(
    m: &Manager,
    link: &Link,
    name: Option<&str>,
    id: u32,
    build: fn(&Link, &Home) -> Result<Value>,
) -> Result {
    let h = if uid_is_valid(id) {
        m.home_by_uid(id)
    } else if let Some(name) = name {
        manager_get_home_by_name(m, name)
    } else {
        for h in m.homes.values() {
            link.reply(build(link, h)?)?;
        }
        return Ok(());
    };
    // Without a reply the client is told that there is no such record.
    let Some(h) = h.map(|h| &m[h]) else {
        return Ok(());
    };
    if !matches(h, name, id) {
        return link.error(CONFLICTING_RECORD_FOUND, Value::Null);
    }
    link.reply(build(link, h)?)
}

pub fn vl_method_get_user_record(
    m: &mut Manager,
    link: &Link,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    const TABLE: &[DispatchField<LookupParameters>] = dispatch_table! { LookupParameters;
        "uid", VariantType::Unsigned, json::dispatch_uid_gid, id, 0;
        "userName", VariantType::String, json::dispatch_user_group_name, user_name, RELAX;
        "service", VariantType::String, json::dispatch_string, service, 0;
    };
    let Some(p) = dispatch(m, link, parameters, TABLE)? else {
        return Ok(());
    };
    get_records(m, link, p.user_name.as_deref(), p.id, build_user_json)
}

pub fn vl_method_get_group_record(
    m: &mut Manager,
    link: &Link,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    const TABLE: &[DispatchField<LookupParameters>] = dispatch_table! { LookupParameters;
        "gid", VariantType::Unsigned, json::dispatch_uid_gid, id, 0;
        "groupName", VariantType::String, json::dispatch_user_group_name, group_name, RELAX;
        "service", VariantType::String, json::dispatch_string, service, 0;
    };
    let Some(p) = dispatch(m, link, parameters, TABLE)? else {
        return Ok(());
    };
    get_records(m, link, p.group_name.as_deref(), p.id, build_group_json)
}

fn reply_membership(link: &Link, user_name: &str, group_name: &str) -> Result {
    link.reply(
        Builder::new()
            .string("userName", user_name)
            .string("groupName", group_name),
    )
}

fn is_member(h: &Home, group_name: &str) -> bool {
    strv_contains(&h.record.member_of, group_name) || h.record.matches_user_name(group_name)
}

pub fn vl_method_get_memberships(
    m: &mut Manager,
    link: &Link,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    const TABLE: &[DispatchField<LookupParameters>] = dispatch_table! { LookupParameters;
        "userName", VariantType::String, json::dispatch_user_group_name, user_name, RELAX;
        "groupName", VariantType::String, json::dispatch_user_group_name, group_name, RELAX;
        "service", VariantType::String, json::dispatch_string, service, 0;
    };
    let Some(p) = dispatch(m, link, parameters, TABLE)? else {
        return Ok(());
    };

    match (p.user_name.as_deref(), p.group_name.as_deref()) {
        (Some(user), group) => {
            let Some(h) = manager_get_home_by_name(m, user).map(|h| &m[h]) else {
                return Ok(());
            };
            match group {
                Some(group) if is_member(h, group) => reply_membership(link, &h.user_name, group)?,
                Some(_) => {}
                None => {
                    for i in &h.record.member_of {
                        reply_membership(link, &h.user_name, i)?;
                    }
                    reply_membership(link, &h.user_name, &h.user_name)?;
                }
            }
        }
        (None, Some(group)) => {
            for h in m.homes.values().filter(|h| is_member(h, group)) {
                reply_membership(link, &h.user_name, group)?;
            }
        }
        (None, None) => {
            for h in m.homes.values() {
                reply_membership(link, &h.user_name, &h.user_name)?;
                for j in &h.record.member_of {
                    reply_membership(link, &h.user_name, j)?;
                }
            }
        }
    }
    Ok(())
}
