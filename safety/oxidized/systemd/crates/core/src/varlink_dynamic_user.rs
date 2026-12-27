//! `src/core/varlink-dynamic-user.c`: io.systemd.UserDatabase, for the users of DynamicUser=.

use std::rc::Weak;

use sd_basic::uid_classification::uid_is_dynamic;
use sd_basic::user_util::{NOLOGIN, uid_is_valid};
use sd_basic::{Errno, Result};
use sd_varlink::json::{self, Builder, DispatchField, Value, VariantType};
use sd_varlink::{MethodFlags, dispatch_table};

use crate::dynamic_user::{
    dynamic_user_current, dynamic_user_lookup_name, dynamic_user_lookup_uid,
};
use crate::manager::Manager;
use crate::varlink::VarlinkLink;

const SERVICE: &str = "io.systemd.DynamicUser";
const ERROR_NO_RECORD_FOUND: &str = "io.systemd.UserDatabase.NoRecordFound";
const ERROR_BAD_SERVICE: &str = "io.systemd.UserDatabase.BadService";
const ERROR_CONFLICTING_RECORD_FOUND: &str = "io.systemd.UserDatabase.ConflictingRecordFound";

/// The same for users and groups, as each dynamic user has a group with the same name and ID.
struct LookupParameters {
    name: Option<String>,
    id: u32,
    service: Option<String>,
}

impl Default for LookupParameters {
    fn default() -> Self {
        Self {
            name: None,
            id: u32::MAX,
            service: None,
        }
    }
}

impl LookupParameters {
    fn matches(&self, name: &str, id: u32) -> bool {
        self.name.as_deref().is_none_or(|n| n == name) && (!uid_is_valid(self.id) || self.id == id)
    }
}

fn build_user_json(user_name: &str, uid: u32) -> Value {
    let record = Builder::new()
        .string("userName", user_name)
        .unsigned("uid", uid)
        .unsigned("gid", uid)
        .string("realName", "Dynamic User")
        .string("homeDirectory", "/")
        .string("shell", NOLOGIN)
        .boolean("locked", true)
        .string("service", SERVICE)
        .string("disposition", "dynamic");
    Builder::new().pair("record", record).build()
}

fn build_group_json(group_name: &str, gid: u32) -> Value {
    let record = Builder::new()
        .string("groupName", group_name)
        .string("description", "Dynamic Group")
        .unsigned("gid", gid)
        .string("service", SERVICE)
        .string("disposition", "dynamic");
    Builder::new().pair("record", record).build()
}

fn lookup(
    m: &Manager,
    link: &VarlinkLink,
    p: &LookupParameters,
    build_json: fn(&str, u32) -> Value,
) -> Result {
    let found = if uid_is_valid(p.id) {
        dynamic_user_lookup_uid(m, p.id).map(|name| (name, p.id))
    } else if let Some(name) = &p.name {
        dynamic_user_lookup_name(m, name).map(|uid| (name.clone(), uid))
    } else {
        // By name, as the order of the table is a different one every time.
        let mut users: Vec<_> = m.dynamic_users.values().filter_map(Weak::upgrade).collect();
        users.sort_unstable_by(|a, b| a.name.cmp(&b.name));
        for d in users {
            match dynamic_user_current(&d) {
                Ok(uid) if uid_is_dynamic(uid) => link.reply(build_json(&d.name, uid))?,
                // Not dynamic, or not realized yet.
                Ok(_) | Err(Errno::EAGAIN) => {}
                Err(e) => return Err(e),
            }
        }
        return Ok(());
    };
    match found {
        Ok((name, id)) if p.matches(&name, id) => link.reply(build_json(&name, id)),
        Ok(_) => link.error(ERROR_CONFLICTING_RECORD_FOUND, Value::Null),
        Err(Errno::ESRCH) => Ok(()),
        Err(e) => Err(e),
    }
}

pub fn vl_method_get_user_record(
    m: &mut Manager,
    link: &VarlinkLink,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    static DISPATCH_TABLE: &[DispatchField<LookupParameters>] = dispatch_table! { LookupParameters;
        "uid",      VariantType::Unsigned, json::dispatch_uid_gid,         id,      0;
        "userName", VariantType::String,   json::dispatch_user_group_name, name,    json::RELAX;
        "service",  VariantType::String,   json::dispatch_string,          service, 0;
    };
    let mut p = LookupParameters::default();
    link.dispatch(parameters, DISPATCH_TABLE, &mut p)?;

    if p.service.as_deref() != Some(SERVICE) {
        return link.error(ERROR_BAD_SERVICE, Value::Null);
    }
    link.set_sentinel(Some(ERROR_NO_RECORD_FOUND))?;
    lookup(m, link, &p, build_user_json)
}

pub fn vl_method_get_group_record(
    m: &mut Manager,
    link: &VarlinkLink,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    static DISPATCH_TABLE: &[DispatchField<LookupParameters>] = dispatch_table! { LookupParameters;
        "gid",       VariantType::Unsigned, json::dispatch_uid_gid,         id,      0;
        "groupName", VariantType::String,   json::dispatch_user_group_name, name,    json::RELAX;
        "service",   VariantType::String,   json::dispatch_string,          service, 0;
    };
    let mut p = LookupParameters::default();
    link.dispatch(parameters, DISPATCH_TABLE, &mut p)?;

    link.set_sentinel(Some(ERROR_NO_RECORD_FOUND))?;
    if p.service.as_deref() != Some(SERVICE) {
        return link.error(ERROR_BAD_SERVICE, Value::Null);
    }
    lookup(m, link, &p, build_group_json)
}

pub fn vl_method_get_memberships(
    _: &mut Manager,
    link: &VarlinkLink,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    #[derive(Default)]
    struct Parameters {
        user_name: Option<String>,
        group_name: Option<String>,
        service: Option<String>,
    }
    static DISPATCH_TABLE: &[DispatchField<Parameters>] = dispatch_table! { Parameters;
        "userName",  VariantType::String, json::dispatch_user_group_name, user_name,  json::RELAX;
        "groupName", VariantType::String, json::dispatch_user_group_name, group_name, json::RELAX;
        "service",   VariantType::String, json::dispatch_string,          service,    0;
    };
    let mut p = Parameters::default();
    link.dispatch(parameters, DISPATCH_TABLE, &mut p)?;

    if p.service.as_deref() != Some(SERVICE) {
        return link.error(ERROR_BAD_SERVICE, Value::Null);
    }
    // Dynamic users have no auxiliary groups.
    link.error(ERROR_NO_RECORD_FOUND, Value::Null)
}
